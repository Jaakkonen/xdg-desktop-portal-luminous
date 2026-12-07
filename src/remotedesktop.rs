mod dispatch;
mod remote_thread;
mod state;

use libwayshot::WayshotConnection;
use libwaysip::{SelectionType, WaySip};
pub use remote_thread::RemoteControl;
use stream_message::SERVER_SOCK;
use wayland_client::protocol::wl_output;

use std::collections::HashMap;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, LazyLock};

use reis::eis;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zbus::{
    Fd, ObjectPath, OwnedObjectPath, OwnedVariant, Type, Variant,
    as_variant::{self, optional},
};
use zbus::{interface, object_server::ResponseDispatchNotifier};

use crate::PortalResponse;
use crate::backend::get_wlconnection;
use crate::dialog::{CopySelect, Message, PermissionMode, PermissionResult};
use crate::pipewirethread::CastTarget;
use crate::pipewirethread::ScreencastThread;
use crate::request::RequestInterface;
use crate::session::{
    DeviceType, PersistMode, SESSIONS, Session, SessionType, SourceType, append_session,
};
use crate::settings::WHITE_LIST_MAINTAINER;
use crate::utils::get_selection_from_socket;

use crate::eis_server::{EIS_SERVER, EisRegion, EisServerMsg};

use crate::utils::{InputEvent, InputRequest};

use crate::settings::SETTING_CONFIG;

use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{Receiver as FutReceiver, Sender as FutSender},
};

#[derive(Type, Debug, Default, Serialize, Deserialize)]
/// Specified options for a [`Screencast::create_session`] request.
#[zvariant(signature = "dict")]
struct SessionCreateResult {
    #[serde(with = "as_variant")]
    handle_token: String,
}

#[derive(Clone, Serialize, Deserialize, Type, Default, Debug)]
/// A PipeWire stream.
pub struct Stream(u32, StreamProperties);

#[derive(Clone, Default, Type, Debug, Serialize, Deserialize)]
/// The stream properties.
#[zvariant(signature = "dict")]
struct StreamProperties {
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    id: Option<String>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    position: Option<(i32, i32)>,
    #[serde(with = "as_variant")]
    size: (i32, i32),
    #[serde(with = "as_variant")]
    source_type: SourceType,
}

// TODO: this is copy from ashpd, but the dict is a little different from xdg_desktop_portal
#[derive(Clone, Default, Debug, Type, Serialize, Deserialize)]
#[zvariant(signature = "dict")]
struct RemoteStartReturnValue {
    #[serde(with = "as_variant")]
    streams: Vec<Stream>,
    #[serde(with = "as_variant")]
    devices: DeviceType,
    #[serde(with = "as_variant")]
    clipboard_enabled: bool,
    #[serde(with = "as_variant")]
    screen_share_enabled: bool,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    restore_data: Option<RestoreData>,
}

fn remote_start_response(
    session_handle: &ObjectPath<'_>,
    value: RemoteStartReturnValue,
) -> ResponseDispatchNotifier<PortalResponse<RemoteStartReturnValue>> {
    let clipboard_enabled = value.clipboard_enabled;
    let (response, listener) = ResponseDispatchNotifier::new(PortalResponse::Success(value));
    if clipboard_enabled {
        let key: OwnedObjectPath = session_handle.to_owned().into();
        tokio::spawn(async move {
            listener.await; // resolves once the Start reply is on the bus
            crate::clipboard::spawn_clipboard_forwarder(&key).await;
        });
    }
    response
}

fn remote_start_other() -> ResponseDispatchNotifier<PortalResponse<RemoteStartReturnValue>> {
    ResponseDispatchNotifier::new(PortalResponse::Other).0
}

#[derive(Type, Debug, Default, Deserialize, Serialize, Clone)]
#[zvariant(signature = "(suv)")]
pub struct RestoreData {
    pub vendor_name: String,
    pub version: u32,
    #[serde(with = "as_variant")]
    pub data: LuminousData,
}

pub const VENDOR_NAME: &str = "luminous";
pub const RESTORE_DATA_VERSION: u32 = 1;

impl RestoreData {
    pub fn new(data: LuminousData) -> Self {
        Self {
            vendor_name: VENDOR_NAME.to_owned(),
            version: RESTORE_DATA_VERSION,
            data,
        }
    }
}

#[derive(Type, Debug, Default, Deserialize, Serialize, Clone)]
pub struct LuminousData {
    pub display: String,
}

#[derive(Type, Debug, Default, Deserialize, Serialize)]
/// Specified options for a [`RemoteDesktop::select_devices`] request.
#[zvariant(signature = "dict")]
pub struct SelectDevicesOptions {
    /// A string that will be used as the last element of the handle.
    /// The device types to request remote controlling of. Default is all.
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub types: Option<DeviceType>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub restore_data: Option<RestoreData>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub persist_mode: Option<PersistMode>,
}

pub struct RemoteSessionData {
    pub session_handle: String,
    pub cast_thread: Option<ScreencastThread>,
    pub remote_control: RemoteControl,
    pub restore_data: Option<RestoreData>,
    stream_properties: StreamProperties,
    pointer: PointerMapping,
    eis_regions: Vec<EisRegion>,
}

impl RemoteSessionData {
    fn new(
        session_handle: String,
        cast_thread: Option<ScreencastThread>,
        remote_control: RemoteControl,
        restore_data: impl Into<Option<RestoreData>>,
        stream_properties: StreamProperties,
        pointer: PointerMapping,
        eis_regions: Vec<EisRegion>,
    ) -> Self {
        Self {
            session_handle,
            cast_thread,
            remote_control,
            restore_data: restore_data.into(),
            stream_properties,
            pointer,
            eis_regions,
        }
    }
}

impl RemoteSessionData {
    fn stop(&self) {
        self.remote_control.stop();
        if let Some(cast_thread) = &self.cast_thread {
            cast_thread.stop();
        }
        EIS_SERVER
            .0
            .send(EisServerMsg::RemoveListener(self.session_handle.clone()))
            .unwrap();
    }

    fn streams(&self) -> Vec<Stream> {
        let Some(cast_thread) = &self.cast_thread else {
            return vec![];
        };
        vec![Stream(
            cast_thread.node_id(),
            self.stream_properties.clone(),
        )]
    }
}

pub static REMOTE_SESSIONS: LazyLock<Arc<Mutex<Vec<RemoteSessionData>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(Vec::new())));

pub async fn append_remote_session(session: RemoteSessionData) {
    let mut sessions = REMOTE_SESSIONS.lock().await;
    sessions.push(session)
}

pub async fn remove_remote_session(session_handle: ObjectPath<'_>) {
    let mut sessions = REMOTE_SESSIONS.lock().await;
    let Some(index) = sessions
        .iter()
        .position(|the_session| the_session.session_handle == session_handle.as_str())
    else {
        return;
    };
    sessions[index].stop();
    tracing::info!("session {} is stopped", sessions[index].session_handle);
    sessions.remove(index);
}

async fn notify_input_event(
    session_handle: ObjectPath<'_>,
    event: InputRequest,
) -> zbus::fdo::Result<()> {
    notify_session_input_event(session_handle, |_| event).await
}

/// D-Bus clients give absolute coordinates in the stream, i.e. relative to
/// the selected output; the virtual pointer takes them relative to the
/// layout's bounding box.
async fn notify_stream_input_event(
    session_handle: ObjectPath<'_>,
    x: f64,
    y: f64,
    event: impl FnOnce(f64, f64) -> InputRequest,
) -> zbus::fdo::Result<()> {
    notify_session_input_event(session_handle, |session| {
        let (x, y) = session.pointer.stream_to_pointer(x, y);
        event(x, y)
    })
    .await
}

async fn notify_session_input_event(
    session_handle: ObjectPath<'_>,
    event: impl FnOnce(&RemoteSessionData) -> InputRequest,
) -> zbus::fdo::Result<()> {
    let mut remote_sessions = REMOTE_SESSIONS.lock().await;
    let Some(session) = remote_sessions
        .iter_mut()
        .find(|session| session.session_handle == session_handle.to_string())
    else {
        return Ok(());
    };
    let event = event(session);
    let remote_control = &session.remote_control;
    remote_control
        .sender
        .send(event)
        .map_err(|_| zbus::Error::Failure("Send failed".to_string()))?;
    Ok(())
}

fn option_bool(options: &HashMap<String, Variant<'_>>, key: &str) -> bool {
    options
        .get(key)
        .and_then(|value| value.downcast_ref::<bool>().ok())
        .unwrap_or(false)
}

pub async fn handle_input_event(
    InputEvent {
        session_handle,
        request,
    }: InputEvent,
) {
    if let Ok(path) = ObjectPath::try_from(session_handle) {
        let _ = notify_input_event(path, request).await;
    }
}

#[derive(Debug)]
pub struct RemoteDesktopBackend {
    last_file: Option<UnixStream>,
    sender: FutSender<Message>,
    receiver: FutReceiver<CopySelect>,
}

impl RemoteDesktopBackend {
    pub fn new(sender: FutSender<Message>, receiver: FutReceiver<CopySelect>) -> Self {
        Self {
            last_file: None,
            sender,
            receiver,
        }
    }
}

// One call at a time, in order: with a task per call, a press and its release sent back to back
// could swap, leaving the button or key held
#[interface(name = "org.freedesktop.impl.portal.RemoteDesktop", spawn = false)]
impl RemoteDesktopBackend {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn available_device_types(&self) -> u32 {
        (DeviceType::Keyboard | DeviceType::Pointer | DeviceType::TouchScreen).bits()
    }

    async fn create_session(
        &mut self,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: String,
        _options: HashMap<String, Variant<'_>>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<PortalResponse<SessionCreateResult>> {
        tracing::info!(
            "Start remoting: path :{}, appid: {}",
            request_handle.as_str(),
            app_id
        );
        if SETTING_CONFIG.lock().await.remote_permission_check
            // If it is failed
            && !WHITE_LIST_MAINTAINER.check_remote(&app_id).await
        {
            self.sender
                .send(Message::PermissionDialog {
                    message: format!("Allow '{}' to make remote?", app_id),
                    mode: PermissionMode::Remote,
                    id_valid: !app_id.is_empty(),
                })
                .await
                .map_err(|e| zbus::Error::Failure(e.to_string()))?;

            match self.receiver.next().await {
                Some(CopySelect::Permission(PermissionResult::AlwaysAllow)) => {
                    WHITE_LIST_MAINTAINER.add_remote_whitelist(&app_id).await;
                }
                Some(CopySelect::Permission(PermissionResult::AllowOnce)) => {}
                _ => {
                    return Ok(PortalResponse::Cancelled);
                }
            }
            // reserve time to let dialog disappear
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        server
            .at(
                request_handle.clone(),
                RequestInterface {
                    handle_path: request_handle.clone().into(),
                    close_action: None,
                },
            )
            .await?;
        let current_session = Session::new(session_handle.clone(), SessionType::Remote);
        append_session(current_session.clone()).await;
        server.at(session_handle.clone(), current_session).await?;
        Ok(PortalResponse::Success(SessionCreateResult {
            handle_token: session_handle.to_string(),
        }))
    }

    async fn select_devices(
        &self,
        _request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: String,
        options: SelectDevicesOptions,
    ) -> zbus::fdo::Result<PortalResponse<HashMap<String, OwnedVariant>>> {
        let mut locked_sessions = SESSIONS.lock().await;
        let Some(index) = locked_sessions
            .iter()
            .position(|this_session| this_session.handle_path == session_handle.clone().into())
        else {
            tracing::warn!("No session is created or it is removed");
            return Ok(PortalResponse::Other);
        };
        if locked_sessions[index].session_type != SessionType::Remote {
            return Ok(PortalResponse::Other);
        }
        locked_sessions[index].set_remote_options(options);
        Ok(PortalResponse::Success(HashMap::new()))
    }

    async fn start(
        &mut self,
        _request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, Variant<'_>>,
        #[zbus(connection)] dbus_connection: &zbus::Connection,
    ) -> zbus::fdo::Result<ResponseDispatchNotifier<PortalResponse<RemoteStartReturnValue>>> {
        let mut locked_sessions = SESSIONS.lock().await;
        let Some(index) = locked_sessions
            .iter()
            .position(|this_session| this_session.handle_path == session_handle.clone().into())
        else {
            tracing::warn!("No session is created or it is removed");
            return Ok(remote_start_other());
        };

        let current_session = &mut locked_sessions[index];
        if current_session.session_type != SessionType::Remote {
            return Ok(remote_start_other());
        }
        let device_type = current_session.device_type;
        let clipboard_requested = current_session.clipboard_requested;

        let remote_sessions = REMOTE_SESSIONS.lock().await;
        if let Some(session) = remote_sessions
            .iter()
            .find(|session| session.session_handle == session_handle.to_string())
        {
            let restore_data = session.restore_data.clone();
            let streams = session.streams();
            drop(remote_sessions);
            let clipboard_enabled = clipboard_requested
                && crate::clipboard::ensure_clipboard_session(
                    &session_handle,
                    dbus_connection.clone(),
                )
                .await;
            return Ok(remote_start_response(
                &session_handle,
                RemoteStartReturnValue {
                    streams,
                    devices: device_type,
                    clipboard_enabled,
                    screen_share_enabled: current_session.screen_share_enabled,
                    restore_data,
                },
            ));
        }

        let screen_share_enabled = current_session.screen_share_enabled;
        let mut streams = vec![];
        let mut cast_thread = None;
        let connection =
            libwayshot::WayshotConnection::from_connection(get_wlconnection()).unwrap();
        let RemoteInfo {
            x,
            y,
            width,
            height,
            wl_output,
            output_name,
        } = if let Some(RestoreData {
            vendor_name,
            version,
            data,
        }) = current_session.restore_data.clone()
            && current_session.persist_mode.is_persist()
            && vendor_name == VENDOR_NAME
            && version == RESTORE_DATA_VERSION
            && let Some(display) = connection
                .get_all_outputs()
                .iter()
                .find(|output_info| output_info.name == data.display)
        {
            let libwayshot::region::Position { x, y } = display.logical_region.inner.position;
            // EIS / virtual-pointer coords are compositor-logical (fractional scale).
            // Match input_capture, which already uses logical_region.
            let libwayshot::region::Size { width, height } = display.logical_region.inner.size;
            RemoteInfo {
                x,
                y,
                width,
                height,
                output_name: display.name.to_owned(),
                wl_output: display.wl_output.clone(),
            }
        } else {
            get_monitor_info_from_socket(&connection)?
        };
        // The stream is the selected output, in compositor logical coordinates.
        let stream_properties = StreamProperties {
            position: Some((x, y)),
            size: (width as i32, height as i32),
            source_type: SourceType::Monitor,
            ..Default::default()
        };
        let outputs: Vec<_> = connection
            .get_all_outputs()
            .iter()
            .map(LogicalRect::from)
            .collect();
        let monitor = LogicalRect {
            x,
            y,
            width,
            height,
        };
        let layout = LayoutBox::new(&outputs, monitor);
        let pointer = layout.pointer_mapping(monitor);
        if layout.is_empty() {
            tracing::warn!(
                "No output has a logical size; absolute pointer and touch input is ignored"
            );
        }
        if screen_share_enabled {
            let show_cursor = current_session.cursor_mode.show_cursor();

            let output = wl_output;

            let cast_thread_target =
                ScreencastThread::start_cast(show_cursor, CastTarget::Screen(output), connection)
                    .await
                    .map_err(|e| {
                        zbus::Error::Failure(format!("cannot start pipewire stream, error: {e}"))
                    })?;

            let node_id = cast_thread_target.node_id();
            streams.push(Stream(node_id, stream_properties.clone()));
            cast_thread = Some(cast_thread_target);
        }
        let remote_control = RemoteControl::init(layout.width, layout.height);
        // EIS clients send absolute coordinates inside these regions, which use
        // the virtual pointer's space: EIS regions cannot be negative.
        let eis_regions = layout.eis_regions(&outputs);
        let restore_data = current_session.persist_mode.is_persist().then(|| {
            RestoreData::new(LuminousData {
                display: output_name,
            })
        });
        current_session.restore_data = restore_data.clone();
        let _ = current_session;
        drop(remote_sessions);
        append_remote_session(RemoteSessionData::new(
            session_handle.to_string(),
            cast_thread,
            remote_control,
            restore_data.clone(),
            stream_properties,
            pointer,
            eis_regions,
        ))
        .await;
        drop(locked_sessions);
        let clipboard_enabled = clipboard_requested
            && crate::clipboard::ensure_clipboard_session(&session_handle, dbus_connection.clone())
                .await;
        Ok(remote_start_response(
            &session_handle,
            RemoteStartReturnValue {
                streams,
                devices: device_type,
                clipboard_enabled,
                screen_share_enabled,
                restore_data,
            },
        ))
    }

    // keyboard and else
    async fn notify_pointer_motion(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        dx: f64,
        dy: f64,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(session_handle, InputRequest::PointerMotion { dx, dy }).await
    }

    async fn notify_pointer_motion_absolute(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        _steam: u32,
        x: f64,
        y: f64,
    ) -> zbus::fdo::Result<()> {
        notify_stream_input_event(session_handle, x, y, |x, y| {
            InputRequest::PointerMotionAbsolute { x, y }
        })
        .await
    }

    async fn notify_pointer_button(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        button: i32,
        state: u32,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(
            session_handle,
            InputRequest::PointerButton { button, state },
        )
        .await
    }

    async fn notify_pointer_axis(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, Variant<'_>>,
        dx: f64,
        dy: f64,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(
            session_handle,
            InputRequest::PointerAxis {
                dx,
                dy,
                finish: option_bool(&options, "finish"),
            },
        )
        .await
    }

    async fn notify_pointer_axis_discrete(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        axis: u32,
        steps: i32,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(
            session_handle,
            InputRequest::PointerAxisDiscrete { axis, steps },
        )
        .await
    }

    async fn notify_keyboard_keycode(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        keycode: i32,
        state: u32,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(
            session_handle,
            InputRequest::KeyboardKeycode { keycode, state },
        )
        .await
    }

    async fn notify_keyboard_keysym(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        keysym: i32,
        state: u32,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(
            session_handle,
            InputRequest::KeyboardKeysym { keysym, state },
        )
        .await
    }

    async fn notify_touch_down(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        _stream: u32,
        slot: u32,
        x: f64,
        y: f64,
    ) -> zbus::fdo::Result<()> {
        notify_stream_input_event(session_handle, x, y, |x, y| InputRequest::TouchDown {
            slot,
            x,
            y,
        })
        .await
    }

    async fn notify_touch_motion(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        _stream: u32,
        slot: u32,
        x: f64,
        y: f64,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(session_handle, InputRequest::TouchMotion { slot, x, y }).await
    }

    async fn notify_touch_up(
        &self,
        session_handle: ObjectPath<'_>,
        _options: HashMap<String, Variant<'_>>,
        slot: u32,
    ) -> zbus::fdo::Result<()> {
        notify_input_event(session_handle, InputRequest::TouchUp { slot }).await
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &mut self,
        session_handle: ObjectPath<'_>,
        _app_id: String,
        _options: HashMap<String, Variant<'_>>,
    ) -> zbus::fdo::Result<Fd<'_>> {
        // The regions come from the outputs chosen in Start, which the
        // specification requires before ConnectToEIS.
        let regions = REMOTE_SESSIONS
            .lock()
            .await
            .iter()
            .find(|session| session.session_handle == session_handle.as_str())
            .map(|session| session.eis_regions.clone())
            .ok_or_else(|| {
                zbus::fdo::Error::Failed("ConnectToEIS called before Start".to_owned())
            })?;
        let listener = eis::Listener::bind_auto()
            .map_err(|e| zbus::Error::Failure(format!("Failed to create EIS listener: {}", e)))?;

        let path = listener.path();
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(path).map_err(|e| {
            zbus::Error::Failure(format!("Failed to open unix stream: {path:?} with {e}"))
        })?;
        self.last_file = Some(stream);

        EIS_SERVER
            .0
            .send(EisServerMsg::NewListener(
                listener,
                session_handle.to_string(),
                regions,
            ))
            .unwrap();

        Ok(Fd::from(self.last_file.as_ref().unwrap().as_fd()))
    }
}

#[derive(Debug, Clone)]
pub struct RemoteInfo {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub output_name: String,
    pub wl_output: wl_output::WlOutput,
}

pub fn get_monitor_info_from_socket(
    connection: &WayshotConnection,
) -> zbus::fdo::Result<RemoteInfo> {
    let outputs = connection.get_all_outputs();
    if outputs.len() == 1 {
        let output = &outputs[0];

        let libwayshot::region::Position { x, y } = output.logical_region.inner.position;
        let libwayshot::region::Size { width, height } = output.logical_region.inner.size;
        return Ok(RemoteInfo {
            x,
            y,
            width,
            height,
            output_name: output.name.to_owned(),
            wl_output: output.wl_output.clone(),
        });
    }
    if SERVER_SOCK.exists() {
        let monitors: Vec<String> = outputs.iter().map(|output| output.name.clone()).collect();
        let index = get_selection_from_socket(monitors)?;
        let output = &outputs[index as usize];
        let libwayshot::region::Position { x, y } = output.logical_region.inner.position;
        let libwayshot::region::Size { width, height } = output.logical_region.inner.size;
        Ok(RemoteInfo {
            x,
            y,
            width,
            height,
            output_name: output.name.to_owned(),
            wl_output: output.wl_output.clone(),
        })
    } else {
        let info = match WaySip::new()
            .with_connection(connection.conn.clone())
            .with_selection_type(SelectionType::Screen)
            .get()
        {
            Ok(Some(info)) => info,
            Ok(None) => return Err(zbus::Error::Failure("You cancel it".to_string()).into()),
            Err(e) => return Err(zbus::Error::Failure(format!("wayland error, {e}")).into()),
        };

        let screen_info = info.screen_info;

        let libwaysip::Position { x, y } = screen_info.get_position();
        let libwaysip::Size { width, height } = screen_info.get_size();
        Ok(RemoteInfo {
            x,
            y,
            width: width as u32,
            height: height as u32,
            output_name: screen_info.name.to_owned(),
            wl_output: screen_info.wl_output,
        })
    }
}

/// A rectangle in the compositor's logical coordinate space (`xdg_output`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogicalRect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl From<&libwayshot::output::OutputInfo> for LogicalRect {
    fn from(output: &libwayshot::output::OutputInfo) -> Self {
        let libwayshot::region::Region { position, size } = output.logical_region.inner;
        Self {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        }
    }
}

/// The bounding box of the outputs, origin included. An unbound virtual
/// pointer's `motion_absolute` spans this box (`width` x `height`), and
/// absolute coordinates sent to it are relative to its top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutBox {
    left: i64,
    top: i64,
    width: u32,
    height: u32,
}

impl LayoutBox {
    /// Outputs without a logical size cannot be pointed at and are left out.
    fn new(outputs: &[LogicalRect], monitor: LogicalRect) -> Self {
        let mut edges: Option<(i64, i64, i64, i64)> = None;
        for rect in outputs
            .iter()
            .chain([&monitor])
            .filter(|rect| rect.width > 0 && rect.height > 0)
        {
            let (l, t) = (i64::from(rect.x), i64::from(rect.y));
            let (r, b) = (l + i64::from(rect.width), t + i64::from(rect.height));
            edges = Some(match edges {
                None => (l, t, r, b),
                Some((left, top, right, bottom)) => {
                    (left.min(l), top.min(t), right.max(r), bottom.max(b))
                }
            });
        }
        let (left, top, right, bottom) = edges.unwrap_or_default();
        Self {
            left,
            top,
            width: u32::try_from(right - left).unwrap_or(u32::MAX),
            height: u32::try_from(bottom - top).unwrap_or(u32::MAX),
        }
    }

    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// `rect`'s top-left corner relative to the box's.
    fn offset(&self, rect: LogicalRect) -> (u32, u32) {
        let offset = |position: i32, origin: i64| {
            u32::try_from(i64::from(position) - origin).unwrap_or_default()
        };
        (offset(rect.x, self.left), offset(rect.y, self.top))
    }

    fn pointer_mapping(&self, monitor: LogicalRect) -> PointerMapping {
        let (offset_x, offset_y) = self.offset(monitor);
        PointerMapping { offset_x, offset_y }
    }

    /// One region per output, in the box's coordinates.
    fn eis_regions(&self, outputs: &[LogicalRect]) -> Vec<EisRegion> {
        outputs
            .iter()
            .filter(|rect| rect.width > 0 && rect.height > 0)
            .map(|&rect| {
                let (x, y) = self.offset(rect);
                EisRegion {
                    x,
                    y,
                    width: rect.width,
                    height: rect.height,
                }
            })
            .collect()
    }
}

/// Where the selected monitor's top-left corner lies in the layout box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PointerMapping {
    offset_x: u32,
    offset_y: u32,
}

impl PointerMapping {
    /// Negative stream coordinates stay on the monitor's edge.
    fn stream_to_pointer(&self, x: f64, y: f64) -> (f64, f64) {
        (
            x.max(0.0) + f64::from(self.offset_x),
            y.max(0.0) + f64::from(self.offset_y),
        )
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> LogicalRect {
        LogicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn region(x: u32, y: u32, width: u32, height: u32) -> EisRegion {
        EisRegion {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn layout_at_origin_keeps_compositor_coordinates() {
        let left = rect(0, 0, 3440, 1440);
        let below = rect(760, 1440, 1920, 1200);
        let outputs = [left, below];
        let layout = LayoutBox::new(&outputs, below);
        assert_eq!((layout.width, layout.height), (3440, 2640));
        assert_eq!(
            layout.pointer_mapping(below).stream_to_pointer(10.0, 20.0),
            (770.0, 1460.0)
        );
        assert_eq!(
            layout.eis_regions(&outputs),
            [region(0, 0, 3440, 1440), region(760, 1440, 1920, 1200)]
        );
    }

    #[test]
    fn negative_origin_is_moved_to_zero() {
        let portrait = rect(-1080, -200, 1080, 1920);
        let main = rect(0, 0, 1920, 1080);
        let outputs = [portrait, main];
        let layout = LayoutBox::new(&outputs, main);
        assert_eq!((layout.width, layout.height), (3000, 1920));
        let pointer = layout.pointer_mapping(main);
        assert_eq!(pointer.stream_to_pointer(960.5, 540.0), (2040.5, 740.0));
        assert_eq!(pointer.stream_to_pointer(-10.0, -1.0), (1080.0, 200.0));
        assert_eq!(
            layout.eis_regions(&outputs),
            [region(0, 0, 1080, 1920), region(1080, 200, 1920, 1080)]
        );
    }

    #[test]
    fn outputs_without_logical_size_are_left_out() {
        let main = rect(0, 0, 1920, 1080);
        let unsized_output = rect(-500, -500, 0, 0);
        let outputs = [unsized_output, main];
        let layout = LayoutBox::new(&outputs, main);
        assert_eq!((layout.width, layout.height), (1920, 1080));
        assert_eq!(layout.eis_regions(&outputs), [region(0, 0, 1920, 1080)]);
        assert!(LayoutBox::new(&[unsized_output], unsized_output).is_empty());
    }
}
