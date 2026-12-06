use crate::codex_live::CodexChatMessage;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    path::PathBuf,
};

const HISTORY_LIMIT: usize = 32;
const MAX_HISTORY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub model: String,
    pub messages: Vec<CodexChatMessage>,
}

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub id: String,
    pub title: String,
    pub model: String,
}

#[derive(Default)]
pub(crate) struct History {
    path: Option<PathBuf>,
    entries: Vec<Conversation>,
}

impl History {
    pub fn load(path: PathBuf) -> io::Result<Self> {
        let mut entries: Vec<Conversation> = match File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_HISTORY_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_HISTORY_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "AI history is too large",
                    ));
                }
                serde_json::from_slice(&bytes)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        entries.retain(|entry| !entry.id.is_empty() && entry.id.len() <= 256);
        entries.truncate(HISTORY_LIMIT);
        Ok(Self {
            path: Some(path),
            entries,
        })
    }

    pub fn summaries(&self) -> Vec<HistoryEntry> {
        self.entries
            .iter()
            .map(|entry| HistoryEntry {
                id: entry.id.clone(),
                title: entry.title.clone(),
                model: entry.model.clone(),
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<&Conversation> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn record(
        &mut self,
        id: &str,
        model: &str,
        messages: &[CodexChatMessage],
    ) -> io::Result<()> {
        let Some(first_prompt) = messages.iter().find(|entry| entry.user) else {
            return Ok(());
        };
        let title = self
            .get(id)
            .map(|entry| entry.title.clone())
            .unwrap_or_else(|| {
                first_prompt
                    .body
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(72)
                    .collect()
            });
        self.entries.retain(|entry| entry.id != id);
        self.entries.insert(
            0,
            Conversation {
                id: id.to_string(),
                title,
                model: model.to_string(),
                messages: messages.to_vec(),
            },
        );
        self.entries.truncate(HISTORY_LIMIT);
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> io::Result<()> {
        self.entries.retain(|entry| entry.id != id);
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        if let Some(path) = &self.path {
            crate::settings::write_json_atomic(path, &self.entries)?;
        }
        Ok(())
    }
}
