//! A private, single-binding journal on the serving peer. A controlled replay
//! republishes saved bytes; it is never a new invocation. Locking only covers
//! users of this journal on this machine, not replicated provider elections.

use super::{Answer, Binding, ID, MAX_RECORD_BYTES, MatrixWindow};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Start(ID),
    Save {
        request: ID,
        answer: Answer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<MatrixWindow>,
    },
}

#[derive(Clone)]
pub(super) enum State {
    Empty,
    Started,
    Saved(Answer, Option<MatrixWindow>),
}

pub(super) fn provision(path: &Path, binding: &Binding) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("journal needs a directory")?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    append(&mut file, binding)?;
    // Keep the name durable too, before the generation becomes usable.
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(super) struct Journal {
    file: File,
    last: Option<(ID, State)>,
}

impl Journal {
    pub(super) fn open(path: &Path, binding: &Binding) -> Result<Self> {
        // Do not create on open, not even if the operator still has its key.
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .context("original fixed-call journal is unavailable")?;
        ensure!(file.metadata()?.is_file(), "fixed journal is not a file");
        file.try_lock()
            .context("cannot exclusively observe fixed journal")?;
        let mut reader = BufReader::new(&mut file);
        let mut line = Vec::new();
        ensure!(
            read_line(&mut reader, &mut line)?,
            "missing fixed journal binding"
        );
        let recorded: Binding = serde_json::from_slice(&line)?;
        ensure!(&recorded == binding, "wrong fixed journal binding");
        let mut last = None;
        let mut started = HashSet::new();
        while read_line(&mut reader, &mut line)? {
            match serde_json::from_slice::<Event>(&line)? {
                Event::Start(id) => {
                    ensure!(
                        (binding.permits_sequence() || last.is_none())
                            && started.insert(id.clone()),
                        "repeated fixed journal start"
                    );
                    last = Some((id, State::Started));
                }
                Event::Save {
                    request,
                    answer,
                    window,
                } => {
                    ensure!(
                        matches!(&last, Some((id, State::Started)) if *id == request),
                        "fixed journal completion is not for the latest start"
                    );
                    answer.validate()?;
                    last = Some((request, State::Saved(answer, window)));
                }
            }
        }
        Ok(Self { file, last })
    }

    pub(super) fn state(&self, id: &ID, retired: &HashSet<ID>) -> Result<State> {
        match &self.last {
            None => Ok(State::Empty),
            Some((last, state)) if last == id => Ok(state.clone()),
            // A verified successor may start only if the latest local start
            // is on its retired prefix. A stale replica cannot rewind that
            // fence, even if the historical request remains visible.
            Some((last, _)) if retired.contains(last) => Ok(State::Empty),
            _ => anyhow::bail!("fixed journal is not at or behind this invocation"),
        }
    }

    pub(super) fn start(&mut self, id: &ID) -> Result<()> {
        append(&mut self.file, &Event::Start(id.clone()))
    }

    #[cfg(test)]
    pub(super) fn save(&mut self, id: &ID, answer: &Answer) -> Result<()> {
        self.save_with_window(id, answer, None)
    }

    pub(super) fn save_with_window(
        &mut self,
        id: &ID,
        answer: &Answer,
        window: Option<&MatrixWindow>,
    ) -> Result<()> {
        append(
            &mut self.file,
            &Event::Save {
                request: id.clone(),
                answer: answer.clone(),
                window: window.cloned(),
            },
        )
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    if reader
        .take(MAX_RECORD_BYTES as u64 + 1)
        .read_until(b'\n', line)?
        == 0
    {
        return Ok(false);
    }
    ensure!(
        line.len() <= MAX_RECORD_BYTES && line.ends_with(b"\n"),
        "incomplete fixed journal; cannot prove prior state"
    );
    Ok(true)
}

fn append(file: &mut File, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_all()?;
    Ok(())
}
