//! Local Markdown notes persisted beside Darkboard settings.

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const SCHEMA_VERSION: u32 = 1;
pub const MAX_NOTES: usize = 500;
pub const MAX_TITLE_CHARS: usize = 120;
pub const MAX_BODY_BYTES: usize = 1_048_576;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Note {
    pub title: String,
    pub body: String,
    pub pinned: bool,
    pub modified_unix_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NotesStore {
    notes: Vec<Note>,
}

#[derive(Debug, Deserialize, Serialize)]
struct NotesEnvelope {
    schema_version: u32,
    notes: Vec<Note>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoteError {
    ListFull,
    TitleTooLong,
    BodyTooLong,
    Missing,
}

impl NoteError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::ListFull => "The notes limit is 500; delete a note first",
            Self::TitleTooLong => "Note titles are limited to 120 characters",
            Self::BodyTooLong => "Note content is limited to 1 MiB",
            Self::Missing => "Select a note first",
        }
    }
}

impl NotesStore {
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    pub fn create(&mut self) -> Result<usize, NoteError> {
        if self.notes.len() >= MAX_NOTES {
            return Err(NoteError::ListFull);
        }
        self.notes.insert(
            0,
            Note {
                title: String::new(),
                body: String::new(),
                pinned: false,
                modified_unix_ms: now_unix_ms(),
            },
        );
        Ok(0)
    }

    /// Saves an edit while allowing an empty title during typing.
    pub fn update(&mut self, index: usize, title: &str, body: &str) -> Result<(), NoteError> {
        if index >= self.notes.len() {
            return Err(NoteError::Missing);
        }
        let title = clean_title(title);
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(NoteError::TitleTooLong);
        }
        let body = clean_body(body);
        if body.len() > MAX_BODY_BYTES {
            return Err(NoteError::BodyTooLong);
        }
        let note = &mut self.notes[index];
        note.title = title;
        note.body = body;
        note.modified_unix_ms = now_unix_ms();
        Ok(())
    }

    pub fn toggle_pin(&mut self, index: usize) -> Result<bool, NoteError> {
        let note = self.notes.get_mut(index).ok_or(NoteError::Missing)?;
        note.pinned = !note.pinned;
        note.modified_unix_ms = now_unix_ms();
        Ok(note.pinned)
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.notes.len() {
            return false;
        }
        self.notes.remove(index);
        true
    }

    pub fn append_template(&mut self, index: usize, kind: &str) -> Result<String, NoteError> {
        let note = self.notes.get_mut(index).ok_or(NoteError::Missing)?;
        let template = match kind {
            "heading" => "## Heading",
            "list" => "- List item",
            "checklist" => "- [ ] Task",
            "code" => "```text\ncode\n```",
            "link" => "[Link text](https://)",
            _ => return Err(NoteError::Missing),
        };
        let mut body = note.body.clone();
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(template);
        if body.len() > MAX_BODY_BYTES {
            return Err(NoteError::BodyTooLong);
        }
        note.body = body;
        note.modified_unix_ms = now_unix_ms();
        Ok(note.body.clone())
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let envelope: NotesEnvelope = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid notes file: {error}"))
        })?;
        if envelope.schema_version > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "notes schema {} is newer than {}",
                    envelope.schema_version, SCHEMA_VERSION
                ),
            ));
        }

        let notes = envelope
            .notes
            .into_iter()
            .take(MAX_NOTES)
            .filter_map(|mut note| {
                note.title = clean_title(&note.title);
                note.body = clean_body(&note.body);
                if note.title.chars().count() > MAX_TITLE_CHARS
                    || note.body.len() > MAX_BODY_BYTES
                {
                    return None;
                }
                Some(note)
            })
            .collect();
        Ok(Self { notes })
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "notes path has no parent",
            ));
        };
        fs::create_dir_all(parent)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary_path = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            nonce
        ));
        let serialized = serde_json::to_vec_pretty(&NotesEnvelope {
            schema_version: SCHEMA_VERSION,
            notes: self.notes.clone(),
        })?;
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary_path)?;
            file.write_all(&serialized)?;
            file.write_all(b"\n")?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            match fs::rename(&temporary_path, path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    fs::remove_file(path)?;
                    fs::rename(&temporary_path, path)
                }
                Err(error) => Err(error),
            }
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary_path);
        }
        result
    }

    pub fn path() -> PathBuf {
        crate::settings::settings_path().with_file_name("dashboard-notes.json")
    }
}

pub fn display_title(note: &Note) -> &str {
    let title = note.title.trim();
    if title.is_empty() { "Untitled note" } else { title }
}

pub fn preview(note: &Note) -> &str {
    note.body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("No content yet")
}

pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

fn clean_title(value: &str) -> String {
    value
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .collect::<String>()
        .trim()
        .to_string()
}

fn clean_body(value: &str) -> String {
    value
        .chars()
        .filter(|character| {
            !character.is_control() || matches!(character, '\n' | '\r' | '\t')
        })
        .collect()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
