//! Small local To do list persisted beside Darkboard settings.

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const SCHEMA_VERSION: u32 = 1;
pub const MAX_ITEMS: usize = 200;
pub const MAX_TITLE_CHARS: usize = 160;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TodoItem {
    pub title: String,
    pub completed: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TodoList {
    items: Vec<TodoItem>,
}

#[derive(Debug, Deserialize, Serialize)]
struct TodoEnvelope {
    schema_version: u32,
    items: Vec<TodoItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddError {
    Empty,
    TooLong,
    ListFull,
}

impl AddError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "Enter a task title",
            Self::TooLong => "Task titles are limited to 160 characters",
            Self::ListFull => "The list is full; remove a task first",
        }
    }
}

impl TodoList {
    pub fn items(&self) -> &[TodoItem] {
        &self.items
    }

    pub fn counts(&self) -> (usize, usize) {
        let completed = self.items.iter().filter(|item| item.completed).count();
        (self.items.len() - completed, completed)
    }

    /// Adds an open task at the top of the list, before completed tasks.
    pub fn add(&mut self, title: &str) -> Result<(), AddError> {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(AddError::Empty);
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(AddError::TooLong);
        }
        if self.items.len() >= MAX_ITEMS {
            return Err(AddError::ListFull);
        }
        self.items.insert(
            0,
            TodoItem {
                title: title.to_string(),
                completed: false,
            },
        );
        Ok(())
    }

    /// Toggles a task and keeps unfinished work above completed items.
    pub fn toggle(&mut self, index: usize) -> Option<bool> {
        if index >= self.items.len() {
            return None;
        }
        let mut item = self.items.remove(index);
        item.completed = !item.completed;
        let completed = item.completed;
        let insertion = if completed {
            self.items
                .iter()
                .position(|existing| existing.completed)
                .unwrap_or(self.items.len())
        } else {
            0
        };
        self.items.insert(insertion, item);
        Some(completed)
    }

    pub fn rename(&mut self, index: usize, title: &str) -> Result<(), AddError> {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(AddError::Empty);
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(AddError::TooLong);
        }
        if let Some(item) = self.items.get_mut(index) {
            item.title = title.to_string();
        }
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.items.len() {
            return false;
        }
        self.items.remove(index);
        true
    }

    pub fn clear_completed(&mut self) -> usize {
        let before = self.items.len();
        self.items.retain(|item| !item.completed);
        before - self.items.len()
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let envelope: TodoEnvelope = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid To do list: {error}"))
        })?;
        if envelope.schema_version > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "To do list schema {} is newer than {}",
                    envelope.schema_version, SCHEMA_VERSION
                ),
            ));
        }

        let mut list = Self::default();
        for item in envelope.items {
            let title = item.title.trim();
            if title.is_empty()
                || title.chars().any(char::is_control)
                || title.chars().count() > MAX_TITLE_CHARS
            {
                continue;
            }
            list.items.push(TodoItem {
                title: title.to_string(),
                completed: item.completed,
            });
            if list.items.len() == MAX_ITEMS {
                break;
            }
        }
        list.items
            .sort_by_key(|item| if item.completed { 1_u8 } else { 0_u8 });
        Ok(list)
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "To do path has no parent",
            ));
        };
        fs::create_dir_all(parent)?;
        let temporary_path = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let envelope = TodoEnvelope {
            schema_version: SCHEMA_VERSION,
            items: self.items.clone(),
        };
        let serialized = serde_json::to_vec_pretty(&envelope)?;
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
        crate::settings::settings_path().with_file_name("dashboard-todos.json")
    }
}
