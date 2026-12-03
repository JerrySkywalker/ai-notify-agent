mod observe;

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::{Home, Tool, hooks::Frontend, queue, trace};

const MAX_FRAME: usize = 256 * 1024;
const PENDING_FRAMES: usize = 64;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Client {
    OpencodeCli,
    OpencodeDesktop,
    AgyCli,
    CopilotCli,
}

impl Client {
    fn frontend(self) -> Result<Frontend> {
        let (id, name) = match self {
            Self::OpencodeCli => ("opencode-cli", "OpenCode CLI"),
            Self::OpencodeDesktop => ("opencode-desktop", "OpenCode Desktop"),
            Self::AgyCli => ("agy-cli", "Antigravity CLI"),
            Self::CopilotCli => ("copilot-cli", "GitHub Copilot CLI"),
        };
        Frontend::new(id.to_owned(), name.to_owned())
    }

    fn tool(self) -> Tool {
        match self {
            Self::OpencodeCli | Self::OpencodeDesktop => Tool::OpenCode,
            Self::AgyCli => Tool::AgyCli,
            Self::CopilotCli => Tool::CopilotCli,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Direction {
    ToAgent,
    ToClient,
}

pub(crate) struct Frame {
    pub(crate) direction: Direction,
    pub(crate) bytes: Vec<u8>,
    pub(crate) at_ms: i64,
    pub(crate) generation: u64,
}

pub(crate) enum Record {
    Frame(Frame),
    End,
}

#[derive(Clone)]
struct StreamTap {
    tx: SyncSender<Record>,
    dropped: Arc<AtomicU64>,
}

impl StreamTap {
    fn gap(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn frame(&self, bytes: Vec<u8>, direction: Direction) {
        let message = Record::Frame(Frame {
            direction,
            bytes,
            at_ms: queue::now(),
            generation: self.dropped.load(Ordering::Relaxed),
        });
        if let Err(TrySendError::Full(_)) = self.tx.try_send(message) {
            self.gap();
        }
    }
}

fn forward(
    mut source: impl BufRead,
    mut destination: impl Write,
    direction: Direction,
    tap: Option<&StreamTap>,
) -> io::Result<()> {
    let mut frame = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = source.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(tap) = tap {
            for part in chunk.split_inclusive(|byte| *byte == b'\n') {
                if !oversized && frame.len() + part.len() <= MAX_FRAME {
                    frame.extend_from_slice(part);
                } else if !oversized {
                    oversized = true;
                    frame.clear();
                    tap.gap();
                }
                if part.ends_with(b"\n") {
                    if !oversized {
                        tap.frame(std::mem::take(&mut frame), direction);
                    }
                    oversized = false;
                }
            }
        }
        destination.write_all(chunk)?;
        destination.flush()?;
        let consumed = chunk.len();
        source.consume(consumed);
    }
}

/// Run an explicitly selected ACP stdio child and observe metadata off the forwarding path.
pub fn run(home: Home, client: Client, command: Vec<OsString>) -> Result<i32> {
    let frontend = client.frontend()?;
    run_observed("ACP", command, true, move |rx| {
        observe_frames(home, frontend, client.tool(), rx)
    })
}

pub(crate) fn run_observed(
    label: &'static str,
    command: Vec<OsString>,
    capture_input: bool,
    observe: impl FnOnce(mpsc::Receiver<Record>) -> Result<()> + Send + 'static,
) -> Result<i32> {
    let (program, args) = command
        .split_first()
        .context("specify the observed agent command")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("cannot start the observed agent")?;
    let (tx, rx) = mpsc::sync_channel(PENDING_FRAMES);
    let tap = StreamTap {
        tx,
        dropped: Arc::new(AtomicU64::new(0)),
    };
    let recorder = thread::spawn(move || {
        if observe(rx).is_err() {
            eprintln!(
                "AINotify {label} observation stopped because the local trace was unavailable."
            );
        }
    });
    let input_tap = tap.clone();
    let stdin = child.stdin.take().expect("child stdin was piped");
    // A client may keep stdin open after its agent exits. The command returns with the
    // owned child without waiting for the forwarding thread's blocking stdin read.
    thread::spawn(move || {
        let _ = forward(
            BufReader::new(io::stdin().lock()),
            stdin,
            Direction::ToAgent,
            capture_input.then_some(&input_tap),
        );
    });
    let stdout = child.stdout.take().expect("child stdout was piped");
    let forwarded = forward(
        BufReader::new(stdout),
        io::stdout().lock(),
        Direction::ToClient,
        Some(&tap),
    );
    if forwarded.is_err() {
        let _ = child.kill();
    }
    let exited = child.wait();
    let _ = tap.tx.send(Record::End);
    if recorder.join().is_err() {
        eprintln!("AINotify {label} observation stopped unexpectedly.");
    }
    forwarded.context("could not forward the observed agent output")?;
    Ok(exited?.code().unwrap_or(1))
}

fn observe_frames(
    home: Home,
    frontend: Frontend,
    tool: Tool,
    rx: mpsc::Receiver<Record>,
) -> Result<()> {
    trace::prepare(&home)?;
    let mut db = trace::writable(&home)?;
    db.busy_timeout(Duration::from_millis(750))?;
    let mut observer = observe::Observer::new(home, frontend, tool);
    let mut generation = 0;
    while let Ok(Record::Frame(frame)) = rx.recv() {
        if frame.generation != generation {
            generation = frame.generation;
            observer.gap();
            eprintln!("AINotify ACP observation skipped data. The protocol continues.");
        }
        if let Ok(message) = serde_json::from_slice::<Value>(&frame.bytes) {
            observer.ingest(&mut db, frame.direction, &message, frame.at_ms)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_unobserved_and_oversized_lines_byte_for_byte() {
        let (tx, rx) = mpsc::sync_channel(8);
        let tap = StreamTap {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        let mut input = b"first\r\n".to_vec();
        input.extend(std::iter::repeat_n(b'-', MAX_FRAME + 5));
        input.extend(b"\nsecond\nunterminated");
        let mut output = Vec::new();
        forward(
            BufReader::with_capacity(32, &input[..]),
            &mut output,
            Direction::ToAgent,
            Some(&tap),
        )
        .unwrap();
        assert_eq!(output, input);
        let frames = rx
            .try_iter()
            .filter_map(|record| match record {
                Record::Frame(frame) => Some((frame.generation, frame.bytes)),
                Record::End => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            frames,
            [(0, b"first\r\n".to_vec()), (1, b"second\n".to_vec())]
        );
    }
}
