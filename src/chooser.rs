//! External source chooser (`screencast_chooser_cmd`), see the README.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use image::RgbaImage;
use libwayshot::{OutputInfo, TopLevel};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::session::{SESSION_CLOSED, SESSIONS};

const THUMBNAIL_SIZE: u32 = 640;

/// A captured source, converted from libwayshot's image version.
pub type Shot = Option<RgbaImage>;

/// The captures of the outputs and of the windows, in request order.
#[derive(Clone)]
pub struct Shots {
    pub screens: Vec<Shot>,
    pub windows: Vec<Shot>,
}

/// How long a chooser may take to exit after `SIGTERM`.
const TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The reply is one short line.
const MAX_REPLY: u64 = 4096;

#[derive(Debug, PartialEq)]
pub enum Choice {
    Screen(usize),
    Window(usize),
    Cancel,
    /// Show the built-in picker instead.
    Builtin,
}

#[derive(Serialize)]
struct Screen<'a> {
    name: &'a str,
    description: &'a str,
    width: i32,
    height: i32,
    thumbnail: Option<PathBuf>,
}

#[derive(Serialize)]
struct Window<'a> {
    title: &'a str,
    app_id: &'a str,
    thumbnail: Option<PathBuf>,
}

#[derive(Serialize)]
struct Request<'a> {
    app_id: &'a str,
    screens: Vec<Screen<'a>>,
    windows: Vec<Window<'a>>,
}

/// The configured chooser command, if any.
pub async fn configured() -> Option<String> {
    crate::settings::SETTING_CONFIG
        .lock()
        .await
        .screencast_chooser_cmd
        .clone()
        .filter(|command| !command.trim().is_empty())
}

/// Writes a PNG thumbnail of each capture into `dir`. Runs on a blocking thread.
fn save_thumbnails(shots: &[Shot], dir: &Path, kind: &str) -> Vec<Option<PathBuf>> {
    shots
        .iter()
        .enumerate()
        .map(|(index, shot)| save_thumbnail(shot, dir.join(format!("{kind}-{index}.png"))))
        .collect()
}

fn save_thumbnail(shot: &Shot, path: PathBuf) -> Option<PathBuf> {
    let image = shot.as_ref()?;
    let (width, height) = image.dimensions();
    let scale = (THUMBNAIL_SIZE as f64 / width.max(height).max(1) as f64).min(1.0);
    let thumbnail = image::imageops::thumbnail(
        image,
        ((width as f64 * scale) as u32).max(1),
        ((height as f64 * scale) as u32).max(1),
    );
    match thumbnail.save_with_format(&path, image::ImageFormat::Png) {
        Ok(()) => Some(path),
        Err(e) => {
            tracing::warn!("cannot write chooser thumbnail {}: {e}", path.display());
            None
        }
    }
}

pub fn parse(stdout: &str, screens: usize, windows: usize) -> Choice {
    let reply = stdout.trim();
    let index = |prefix: &str, len: usize| {
        reply
            .strip_prefix(prefix)
            .and_then(|index| index.parse::<usize>().ok())
            .filter(|index| *index < len)
    };
    if let Some(index) = index("screen ", screens) {
        Choice::Screen(index)
    } else if let Some(index) = index("window ", windows) {
        Choice::Window(index)
    } else if reply == "default" {
        Choice::Builtin
    } else {
        if !reply.is_empty() && reply != "cancel" {
            tracing::warn!("source chooser replied {reply:?}; treating it as cancel");
        }
        Choice::Cancel
    }
}

async fn session_open(session_handle: &str) -> bool {
    SESSIONS
        .lock()
        .await
        .iter()
        .any(|session| session.handle_path.as_str() == session_handle)
}

pub async fn choose(
    command: &str,
    session_handle: &str,
    app_id: &str,
    outputs: &[OutputInfo],
    toplevels: &[TopLevel],
    shots: Arc<Shots>,
) -> Choice {
    // Without thumbnails the chooser still runs; the request then has `null`s.
    let runtime_dir = crate::utils::USER_RUNNING_DIR.clone();
    let dir = tempfile::Builder::new()
        .prefix("luminous-chooser-")
        // The thumbnails show screen contents.
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&runtime_dir)
        .inspect_err(|e| tracing::warn!("cannot create chooser directory: {e}"))
        .ok();
    let dir_path = dir.as_ref().map(|dir| dir.path().to_owned());
    let thumbnails = tokio::task::spawn_blocking(move || {
        let save = |shots: &[Shot], kind| match &dir_path {
            Some(dir) => save_thumbnails(shots, dir, kind),
            None => vec![None; shots.len()],
        };
        (
            save(&shots.screens, "screen"),
            save(&shots.windows, "window"),
        )
    })
    .await;
    let (screen_thumbnails, window_thumbnails) = thumbnails.unwrap_or_else(|e| {
        tracing::warn!("cannot write chooser thumbnails: {e}");
        (vec![None; outputs.len()], vec![None; toplevels.len()])
    });
    let request = Request {
        app_id,
        screens: outputs
            .iter()
            .zip(screen_thumbnails)
            .map(|(output, thumbnail)| Screen {
                name: &output.name,
                description: &output.description,
                width: output.logical_region.inner.size.width as i32,
                height: output.logical_region.inner.size.height as i32,
                thumbnail,
            })
            .collect(),
        windows: toplevels
            .iter()
            .zip(window_thumbnails)
            .map(|(toplevel, thumbnail)| Window {
                title: &toplevel.title,
                app_id: &toplevel.app_id,
                thumbnail,
            })
            .collect(),
    };
    let body = match serde_json::to_vec(&request) {
        Ok(body) => body,
        Err(e) => {
            tracing::warn!("cannot encode chooser request: {e}");
            return Choice::Builtin;
        }
    };

    // Its own process group, so closing the session also reaches the
    // processes the shell starts.
    let mut child = match tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("cannot start source chooser {command:?}: {e}");
            return Choice::Builtin;
        }
    };
    let group = child
        .id()
        .and_then(|pid| rustix::process::Pid::from_raw(pid as i32));
    let signal_group = |signal| {
        if let Some(group) = group {
            let _ = rustix::process::kill_process_group(group, signal);
        }
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout =
        tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).take(MAX_REPLY);

    let outcome = {
        let finished = async {
            // A chooser may answer without reading the request.
            match stdin.write_all(&body).await {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e),
                _ => drop(stdin),
            }
            // One line, so a background process that keeps stdout open
            // does not hold the request.
            let mut reply = String::new();
            stdout.read_line(&mut reply).await?;
            let status = child.wait().await?;
            std::io::Result::Ok((status, reply))
        };
        tokio::pin!(finished);
        loop {
            // Register before checking, so a close between the two still wakes us.
            let closed = SESSION_CLOSED.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if !session_open(session_handle).await {
                break None;
            }
            tokio::select! {
                result = &mut finished => break Some(result),
                _ = &mut closed => {}
            }
        }
    };

    let (status, reply) = match outcome {
        None => {
            // Let the chooser close its UI, but do not wait for it forever.
            signal_group(rustix::process::Signal::TERM);
            if tokio::time::timeout(TERM_GRACE, child.wait())
                .await
                .is_err()
            {
                signal_group(rustix::process::Signal::KILL);
                let _ = child.wait().await;
            }
            return Choice::Cancel;
        }
        Some(Err(e)) => {
            tracing::warn!("source chooser failed: {e}");
            signal_group(rustix::process::Signal::KILL);
            let _ = child.wait().await;
            return Choice::Cancel;
        }
        Some(Ok(result)) => result,
    };
    if status.code() == Some(127) {
        tracing::warn!("source chooser {command:?} was not found; cancelling");
        return Choice::Cancel;
    }
    if !status.success() {
        tracing::info!("source chooser exited with {status}; cancelling");
        return Choice::Cancel;
    }
    parse(&reply, request.screens.len(), request.windows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replies() {
        assert_eq!(parse("screen 1\n", 2, 0), Choice::Screen(1));
        assert_eq!(parse("window 0", 0, 1), Choice::Window(0));
        assert_eq!(parse("cancel\n", 2, 2), Choice::Cancel);
        assert_eq!(parse("", 2, 2), Choice::Cancel);
        assert_eq!(parse("screen 2", 2, 2), Choice::Cancel);
        assert_eq!(parse("window -1", 2, 2), Choice::Cancel);
        assert_eq!(parse("default\n", 2, 2), Choice::Builtin);
    }
}
