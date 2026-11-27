//! On-demand recording over a separate channel on the trusted capture socket.
use crate::error::TvError;
use russh::{Channel, ChannelMsg, client::Msg};
use serde::{Deserialize, Serialize};
use std::{io::Write, path::Path, path::PathBuf, time::Duration};
use tokio::{sync::watch, time::timeout};

pub const MAX_SECONDS: u8 = 10;
const DEADLINE: Duration = Duration::from_secs(45);
const MAX_CLIP: usize = 16 * 1024 * 1024;
const READY: &[u8] = b"READY\n";
const WORKER: &str = concat!(include_str!("record/worker.js"), "\nWEBOS_MCP_WORKER_END\n");
const TRANSFER: TvError =
    TvError::failure("Recording transfer failed; TV cleanup could not be confirmed");

#[derive(Clone, Copy, Debug, Default, Deserialize, schemars::JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Profile {
    #[default]
    Balanced,
    Smooth,
}

impl Profile {
    fn dimensions(self) -> (u32, u32, u32) {
        match self {
            Self::Balanced => (1280, 720, 30),
            Self::Smooth => (640, 360, 60),
        }
    }
}

pub enum Request {
    Start {
        profile: Profile,
        seconds: u8,
        id: String,
        shutting_down: watch::Receiver<bool>,
    },
    Status(String),
    Stop(String),
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Report {
    Recording {
        recording_id: String,
    },
    Complete {
        recording_id: String,
        path: PathBuf,
        #[serde(flatten)]
        metadata: Metadata,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Metadata {
    width: u32,
    height: u32,
    frames: u32,
    duration_ms: u32,
    measured_fps: f64,
    largest_gap_ms: f64,
    finished_by: Finish,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Finish {
    Stopped,
    Timeout,
}

#[derive(Clone, Copy, PartialEq)]
enum Command {
    KeepRecording,
    Stop,
    Cancel,
}

#[derive(Clone)]
enum Progress {
    Starting,
    Recording,
    Done {
        result: Result<Report, TvError>,
        cleaned: bool,
    },
}

pub struct Job {
    id: String,
    command: watch::Sender<Command>,
    progress: watch::Receiver<Progress>,
}

impl Job {
    pub fn start(
        channel: Channel<Msg>,
        id: String,
        profile: Profile,
        seconds: u8,
        directory: PathBuf,
        shutting_down: watch::Receiver<bool>,
    ) -> Self {
        let (command, commands) = watch::channel(Command::KeepRecording);
        let (progress, changes) = watch::channel(Progress::Starting);
        let recording_id = id.clone();
        tokio::spawn(async move {
            let transferred = timeout(
                DEADLINE,
                transfer(
                    channel,
                    remote_command(profile, seconds),
                    &progress,
                    commands.clone(),
                    shutting_down.clone(),
                ),
            )
            .await;
            // Linearize cancellation with local publication. Once cancellation
            // wins, even complete bytes already in flight must be discarded.
            let shutdown = shutting_down.borrow();
            let command = commands.borrow();
            let (result, cleaned) = match transferred {
                Ok((output, true)) => (
                    publish_if_requested(
                        if *shutdown { Command::Cancel } else { *command },
                        output,
                        |bytes| save(&bytes, &recording_id, profile, seconds, &directory),
                    ),
                    true,
                ),
                Ok((_, false)) => (Err(TRANSFER), false),
                Err(_) => (
                    Err(TvError::timeout(
                        "Recording timed out; TV cleanup could not be confirmed",
                    )),
                    false,
                ),
            };
            progress.send_replace(Progress::Done { result, cleaned });
        });
        Self {
            id,
            command,
            progress: changes,
        }
    }

    pub fn running(&self) -> bool {
        !matches!(*self.progress.borrow(), Progress::Done { .. })
    }

    pub fn cleanup_confirmed(&self) -> bool {
        matches!(
            *self.progress.borrow(),
            Progress::Done { cleaned: true, .. }
        )
    }

    pub fn matches(&self, id: &str) -> bool {
        self.id == id
    }

    pub async fn ready(&mut self) -> Result<Report, TvError> {
        let started = timeout(
            Duration::from_secs(8),
            self.progress
                .wait_for(|state| !matches!(state, Progress::Starting)),
        )
        .await
        .map(|result| result.map(|_| ()));
        match started {
            Ok(Ok(_)) => self.status(),
            Ok(Err(_)) => Err(TRANSFER),
            Err(_) => {
                self.command.send_replace(Command::Cancel);
                Err(TvError::timeout(
                    "The recorder did not deliver a first frame",
                ))
            }
        }
    }

    pub fn status(&self) -> Result<Report, TvError> {
        match &*self.progress.borrow() {
            Progress::Starting | Progress::Recording => Ok(Report::Recording {
                recording_id: self.id.clone(),
            }),
            Progress::Done { result, .. } => result.clone(),
        }
    }

    async fn wait(&mut self) -> Result<(), TvError> {
        self.progress
            .wait_for(|state| matches!(state, Progress::Done { .. }))
            .await
            .map(|_| ())
            .map_err(|_| TRANSFER)
    }

    pub async fn stop(&mut self) -> Result<Report, TvError> {
        self.command.send_if_modified(|command| {
            if *command != Command::KeepRecording {
                return false;
            }
            *command = Command::Stop;
            true
        });
        self.wait().await?;
        self.status()
    }

    pub async fn close(&mut self) -> Result<(), TvError> {
        self.command.send_replace(Command::Cancel);
        self.wait().await?;
        if self.cleanup_confirmed() {
            Ok(())
        } else {
            Err(TRANSFER)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.command.send_replace(Command::Cancel);
    }
}

fn publish_if_requested(
    command: Command,
    output: Result<Vec<u8>, TvError>,
    publish: impl FnOnce(Vec<u8>) -> Result<Report, TvError>,
) -> Result<Report, TvError> {
    if command == Command::Cancel {
        return Err("Recording was cancelled".into());
    }
    output.and_then(publish)
}

pub fn remote_command(profile: Profile, seconds: u8) -> String {
    let (width, height, fps) = profile.dimensions();
    format!(
        r#"umask 077
backend=/media/developer/webos-mcp-recorder
test -x "$backend/hyperion-webos" && test -r "$backend/libhalgal_backend.so" || exit 2
for tool in node timeout flock gst-launch-1.0; do command -v "$tool" >/dev/null || exit 2; done
exec 9>"$backend/record.lock" || exit 2
flock -n 9 || exit 3
d=$(mktemp -d "$backend/clip.XXXXXX") || exit 2
cleanup() {{
    for pid_file in "$d/capture.pid" "$d/encoder.pid"; do
        [ -f "$pid_file" ] || continue
        pid=$(cat "$pid_file")
        case "$pid" in ''|*[!0-9]*) return 1;; esac
        # Only signal a process still in this recording's private directory.
        [ "$(readlink "/proc/$pid/cwd")" = "$(pwd -P)" ] || continue
        kill -TERM "$pid" 2>/dev/null || true
        i=0
        while [ "$(readlink "/proc/$pid/cwd")" = "$(pwd -P)" ]; do
            i=$((i + 1))
            [ "$i" -lt 25 ] || return 1
            [ "$i" -ne 10 ] || kill -KILL "$pid" 2>/dev/null || true
            sleep 0.1
        done
    done
    rm -rf "$d"
}}
trap 'cleanup' EXIT
cd "$d" || exit 2
export WEBOS_MCP_RECORDER_BACKEND="$backend"
export LD_LIBRARY_PATH="$backend"
# Transfer the worker over stdin; firmware may limit SSH exec request size.
while IFS= read -r line && [ "$line" != WEBOS_MCP_WORKER_END ]; do
    printf '%s\n' "$line" || exit 1
done > worker.js
[ "$line" = WEBOS_MCP_WORKER_END ] || exit 1
timeout -k 4 35 node worker.js {width} {height} {fps} {seconds} 9>&-
result=$?
cleanup || exit 4
trap - EXIT
flock -u 9 || exit 4
exec 9>&-
exit "$result""#
    )
}

async fn transfer(
    mut channel: Channel<Msg>,
    remote: String,
    progress: &watch::Sender<Progress>,
    mut commands: watch::Receiver<Command>,
    mut shutting_down: watch::Receiver<bool>,
) -> (Result<Vec<u8>, TvError>, bool) {
    if channel.exec(true, remote).await.is_err()
        || channel.data_bytes(WORKER.as_bytes()).await.is_err()
    {
        return (Err(TRANSFER), false);
    }
    let mut output = Vec::new();
    let mut cancelled = false;
    let mut ready = false;
    let mut exit = None;
    loop {
        tokio::select! {
            message = channel.wait() => match message {
                Some(ChannelMsg::Data { data }) => {
                    if output.len().saturating_add(data.len()) > MAX_CLIP + 1024 {
                        let _ = channel.close().await;
                        return (Err(TRANSFER), false);
                    }
                    output.extend_from_slice(&data);
                    if !ready && output.starts_with(READY) {
                        ready = true;
                        progress.send_replace(Progress::Recording);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => exit = Some(exit_status),
                Some(_) => {}
                None => break,
            },
            _ = async { let _ = shutting_down.wait_for(|closing| *closing).await; }, if !cancelled => {
                cancelled = true;
                let _ = channel.data_bytes(b"cancel\n".as_slice()).await;
            }
            command = commands.changed(), if !cancelled => {
                let signal = match (command, *commands.borrow_and_update()) {
                    (Ok(()), Command::Stop) => b"stop\n".as_slice(),
                    _ => b"cancel\n".as_slice(),
                };
                cancelled = signal == b"cancel\n";
                // If the channel ended at the same time, a normal exit can
                // still establish completion and cleanup.
                let _ = channel.data_bytes(signal).await;
            }
        }
    }
    match exit {
        Some(0) => (Ok(output), true),
        Some(2) => (
            Err("Recording backend is unavailable on the TV".into()),
            true,
        ),
        Some(3) => (Err("The TV already has an active recorder".into()), true),
        Some(124) => (
            Err(TvError::timeout("The TV recorder exceeded its deadline")),
            true,
        ),
        Some(1) => (
            Err("The TV could not capture or encode the recording".into()),
            true,
        ),
        _ => (Err(TRANSFER), false),
    }
}

fn save(
    output: &[u8],
    id: &str,
    profile: Profile,
    seconds: u8,
    directory: &Path,
) -> Result<Report, TvError> {
    let output = output
        .strip_prefix(READY)
        .ok_or("The TV recorder returned no clip")?;
    let split = output
        .iter()
        .take(1024)
        .position(|&b| b == b'\n')
        .ok_or("The TV recorder returned invalid metadata")?;
    let metadata: Metadata = serde_json::from_slice(&output[..split])
        .map_err(|_| "The TV recorder returned invalid metadata")?;
    let clip = &output[split + 1..];
    let (width, height, fps) = profile.dimensions();
    if metadata.width != width
        || metadata.height != height
        || !(2..=fps * u32::from(seconds)).contains(&metadata.frames)
        || !(1..=u32::from(seconds) * 1000 + 1000).contains(&metadata.duration_ms)
        || !(0.0..=f64::from(fps) * 2.0).contains(&metadata.measured_fps)
        || !(0.0..=f64::from(metadata.duration_ms) + 1.0).contains(&metadata.largest_gap_ms)
        || metadata.bytes != clip.len()
        || clip.len() > MAX_CLIP
        || !valid_mp4(clip)
    {
        return Err("The TV recorder returned an invalid MP4".into());
    }
    let directory = directory.join("recordings");
    std::fs::create_dir_all(&directory).map_err(|_| "Could not create the recordings folder")?;
    let path = directory.join(format!("clip-{id}.mp4"));
    let mut file =
        tempfile::NamedTempFile::new_in(directory).map_err(|_| "Could not save the recording")?;
    file.write_all(clip)
        .map_err(|_| "Could not save the recording")?;
    file.persist_noclobber(&path)
        .map_err(|_| "Could not save the recording")?;
    Ok(Report::Complete {
        recording_id: id.to_owned(),
        path,
        metadata,
    })
}

fn valid_mp4(mut bytes: &[u8]) -> bool {
    let mut found = [false; 3];
    while bytes.len() >= 8 {
        let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if !(8..=bytes.len()).contains(&size) {
            return false;
        }
        match &bytes[4..8] {
            b"ftyp" => found[0] = size >= 16,
            b"mdat" => found[1] = size > 8,
            b"moov" => found[2] = size > 8,
            _ => {}
        }
        bytes = &bytes[size..];
    }
    bytes.is_empty() && found.into_iter().all(|valid| valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut result = ((8 + data.len()) as u32).to_be_bytes().to_vec();
        result.extend(kind);
        result.extend(data);
        result
    }

    #[test]
    fn cancellation_discards_a_complete_response_even_if_it_arrived_after_stop() {
        let result = publish_if_requested(Command::Cancel, Ok(vec![42]), |_| {
            panic!("cancelled recording must not reach the publication callback")
        });
        assert_eq!(result.unwrap_err(), "Recording was cancelled");
    }

    #[test]
    fn publishes_only_complete_bounded_results_and_does_not_overwrite() {
        let fixture = [
            boxed(b"ftyp", b"mp42\0\0\0\0"),
            boxed(b"mdat", b"synthetic frame"),
            boxed(b"moov", b"synthetic metadata"),
        ]
        .concat();
        let dir = tempfile::tempdir().unwrap();
        let metadata = Metadata {
            width: 640,
            height: 360,
            frames: 60,
            duration_ms: 1000,
            measured_fps: 59.0,
            largest_gap_ms: 20.0,
            finished_by: Finish::Timeout,
            bytes: fixture.len(),
        };
        let mut response = READY.to_vec();
        serde_json::to_writer(&mut response, &metadata).unwrap();
        response.push(b'\n');
        response.extend(&fixture);
        let id = "00000000000000000000000000000001";
        assert!(
            save(
                &response[..response.len() - 1],
                id,
                Profile::Smooth,
                1,
                dir.path()
            )
            .is_err()
        );
        assert!(save(&response, id, Profile::Balanced, 1, dir.path()).is_err());
        assert!(!dir.path().join("recordings").exists());
        let Report::Complete { path, .. } =
            save(&response, id, Profile::Smooth, 1, dir.path()).unwrap()
        else {
            panic!("expected completed clip");
        };
        assert_eq!(std::fs::read(path).unwrap(), fixture);
        assert!(save(&response, id, Profile::Smooth, 1, dir.path()).is_err());
        assert_eq!(
            std::fs::read_dir(dir.path().join("recordings"))
                .unwrap()
                .count(),
            1
        );
    }
}
