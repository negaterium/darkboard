use crate::{AiHistoryRow, AiSourceRow, AppWindow};
use darkboard_poc::{
    ai_attachments::Attachment,
    ai_chat::{self, Chat, Connection, Message, Role, Store},
    ai_tools::ToolContext,
    ai_web_search::{self, BraveEndpoint, BraveProvider, Endpoint, Query, SearchProvider, SearchResult, SearXNGProvider},
    settings, utilities,
};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

enum Request {
    Probe {
        done: mpsc::Receiver<Result<Vec<String>, String>>,
    },
    Discover { done: mpsc::Receiver<Result<Vec<String>, String>>, saved_connection: bool },
    Chat {
        done: mpsc::Receiver<ChatOutcome>,
        searching: Option<Arc<AtomicBool>>,
        reply: Arc<Mutex<String>>,
        stop: Arc<AtomicBool>,
        tool_status: Arc<Mutex<String>>,
        tools_enabled: bool,
        prompt: String,
        draft: String,
        attachments: Vec<Attachment>,
    },
}

enum ChatOutcome {
    SearchFailed(String),
    Model(Result<(), String>, Option<SearchEvidence>),
}

struct SearchEvidence {
    results: Vec<SearchResult>,
    query: String,
    captured_at: String,
    provider: String,
}

fn reset_search_draft(ui: &AppWindow) {
    ui.set_ai_web_enabled(false);
}

fn clear_sources(ui: &AppWindow) {
    ui.set_ai_web_sources(ModelRc::default());
    ui.set_ai_web_sources_label("".into());
    ui.set_ai_web_sources_query("".into());
    ui.set_ai_web_sources_open(false);
    ui.set_ai_web_sources_dismissed(false);
}

#[derive(Clone)]
struct RetryPayload {
    draft: String,
    attachments: Vec<Attachment>,
}

fn start_local_probe(
    ui: &AppWindow,
    work: &Rc<RefCell<Option<Request>>>,
    connection: &Connection,
) {
    if connection.model.is_empty() {
        ui.set_ai_connection_state("unknown".into());
        return;
    }
    let probe_connection = connection.clone();
    let (tx, rx) = mpsc::channel();
    if let Err(error) = thread::Builder::new()
        .name("ai-model-startup-probe".into())
        .spawn(move || {
            let _ = tx.send(ai_chat::discover(&probe_connection));
        })
    {
        ui.set_ai_connection_state("failed".into());
        ui.set_ai_local_status(format!("Could not start the local model check: {error}").into());
        return;
    }
    *work.borrow_mut() = Some(Request::Probe { done: rx });
    ui.set_ai_connection_state("checking".into());
    ui.set_ai_local_status("Checking local model connection…".into());
}

fn has_user_work(work: &Option<Request>) -> bool {
    matches!(work, Some(Request::Discover { .. } | Request::Chat { .. }))
}

fn publish_history(ui: &AppWindow, store: &Store, selected: Option<usize>) {
    let query = ui.get_ai_history_query().trim().to_lowercase();
    ui.set_ai_history(ModelRc::new(VecModel::from_iter(
        store
            .chats
            .iter()
            .enumerate()
            .filter(|(_, chat)| crate::ai_history_matches(&query, &chat.title, &chat.model))
            .map(|(index, chat)| AiHistoryRow {
                slot: index as i32,
                key: "".into(),
                title: chat.title.clone().into(),
                model: chat.model.clone().into(),
                selected: selected == Some(index),
            }),
    )));
    ui.set_ai_has_selection(selected.is_some());
    ui.set_ai_chat_title(
        selected
            .map(|index| store.chats[index].title.as_str())
            .unwrap_or_default()
            .into(),
    );
    ui.set_ai_chat_model(
        selected
            .and_then(|index| store.chats.get(index))
            .map(|chat| chat.model.as_str())
            .unwrap_or_default()
            .into(),
    );
    ui.set_ai_chat_endpoint(
        selected
            .and_then(|index| store.chats.get(index))
            .map(|chat| chat.endpoint.as_str())
            .unwrap_or(store.connection.endpoint.as_str())
            .into(),
    );
    ui.set_ai_tools_enabled(
        selected
            .and_then(|index| store.chats.get(index))
            .is_some_and(|chat| chat.tools_enabled),
    );
}

fn local_conversation_changed(_ui: &AppWindow) {
    #[cfg(feature = "ai-voice")]
    _ui.global::<crate::VoiceDictation>().invoke_invalidate();
}

fn publish_messages(ui: &AppWindow, store: &Store, selected: Option<usize>) {
    let messages = selected
        .and_then(|index| store.chats.get(index))
        .map(|chat| chat.messages.as_slice())
        .unwrap_or_default();
    ui.set_ai_messages(ModelRc::new(VecModel::from_iter(messages.iter().map(
        |message| {
            crate::ai_message_row(matches!(message.role, Role::User), message.content.clone())
        },
    ))));
}

fn save(ui: &AppWindow, store: &Store, path: Option<&Path>, success: &str) {
    match path {
        Some(path) => match store.save(path) {
            Ok(()) => ui.set_ai_local_status(success.into()),
            Err(error) => ui.set_ai_local_status(
                format!("{success} · Could not save AI history: {error}").into(),
            ),
        },
        None => ui.set_ai_local_status(
            format!(
                "{success} · AI history file could not be loaded. Changes are kept in this session."
            )
            .into(),
        ),
    }
}

pub fn install(
    ui: &AppWindow,
    attachment_store: Arc<Mutex<Vec<Attachment>>>,
    notify: Rc<dyn Fn(&str, &str)>,
    tool_context: Rc<dyn Fn() -> ToolContext>,
) -> Rc<Timer> {
    install_at(
        ui,
        attachment_store,
        notify,
        tool_context,
        settings::settings_path().with_file_name("ai-chat.json"),
    )
}

fn install_at(
    ui: &AppWindow,
    attachment_store: Arc<Mutex<Vec<Attachment>>>,
    notify: Rc<dyn Fn(&str, &str)>,
    tool_context: Rc<dyn Fn() -> ToolContext>,
    path: PathBuf,
) -> Rc<Timer> {
    let api_key_path = path.with_file_name("ai-api-key.dpapi");
    let brave_key_path = path.with_file_name("brave-search-key.bin");
    let (mut store, path) = match Store::load(&path) {
        Ok(store) => {
            ui.set_ai_local_status("".into());
            (store, Some(path))
        }
        Err(error) => {
            ui.set_ai_local_status(format!("Could not load saved AI chats: {error}").into());
            (Store::default(), None)
        }
    };
    let mut connection = store.connection.clone();
    let brave_key = match ai_chat::load_brave_search_key(&brave_key_path) {
        Ok(key) => key,
        Err(_) => { ui.set_ai_web_settings_status("Saved Brave Search key could not be unlocked; re-enter it and save.".into()); String::new() }
    };
    if connection.validate().is_err() {
        connection = Connection::default();
    }
    if connection.use_key {
        match ai_chat::load_api_key(&api_key_path) {
            Ok(api_key) => connection.api_key = api_key,
            Err(_) => ui.set_ai_local_status(
                "Saved API key could not be unlocked for this Windows account. Re-enter it and save.".into(),
            ),
        }
    }
    // The key is intentionally skipped in serialized history, but it must be
    // part of the in-memory baseline or the send guard treats it as unsaved.
    store.connection = connection.clone();
    ui.set_ai_endpoint(connection.endpoint.clone().into());
    ui.set_ai_active_model(connection.model.clone().into());
    ui.set_ai_model(connection.model.clone().into());
    ui.set_ai_use_key(connection.use_key);
    ui.set_ai_api_key(connection.api_key.clone().into());
    ui.set_ai_local_available(true);
    if let Ok(endpoint) = Endpoint::parse(&store.web_search_endpoint) {
        ui.set_ai_web_endpoint(endpoint.as_str().into());
        ui.set_ai_web_destination(endpoint.as_str().into());
    }
    ui.set_ai_web_provider_choice(match store.web_search_provider.as_str() { "searxng" => "SearXNG", "brave" => "Brave Search", _ => "Not configured" }.into());
    ui.set_ai_brave_api_key(brave_key.clone().into());

    let store = Rc::new(RefCell::new(store));
    let brave_key = Rc::new(RefCell::new(brave_key));
    let selected = Rc::new(RefCell::new(None::<usize>));
    let work = Rc::new(RefCell::new(None::<Request>));
    let retry = Rc::new(RefCell::new(None::<RetryPayload>));
    let poll_timer = Rc::new(Timer::default());
    let poll_callback = Rc::new(RefCell::new(None::<Rc<dyn Fn()>>));
    let start_polling: Rc<dyn Fn()> = {
        let timer = Rc::clone(&poll_timer);
        let callback = Rc::clone(&poll_callback);
        Rc::new(move || {
            let Some(callback) = callback.borrow().as_ref().cloned() else {
                return;
            };
            timer.start(TimerMode::Repeated, Duration::from_millis(80), move || callback());
        })
    };
    let stop_polling: Rc<dyn Fn()> = {
        let timer = Rc::clone(&poll_timer);
        Rc::new(move || timer.stop())
    };
    ui.set_ai_retry_available(false);
    ui.set_ai_failed_reply("".into());
    publish_history(ui, &store.borrow(), None);
    start_local_probe(ui, &work, &connection);

    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let brave_key = Rc::clone(&brave_key);
        let work = Rc::clone(&work);
        let path = path.clone();
        let brave_key_path = brave_key_path.clone();
        ui.on_ai_web_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_ai_provider_local() || has_user_work(&work.borrow()) { return; }
            let choice = ui.get_ai_web_provider_choice();
            let provider = match choice.as_str() { "SearXNG" => "searxng", "Brave Search" => "brave", _ => "" };
            let raw = ui.get_ai_web_endpoint();
            let saved = if provider != "searxng" || raw.trim().is_empty() {
                String::new()
            } else {
                match Endpoint::parse(raw.as_str()) {
                    Ok(endpoint) => endpoint.as_str().to_owned(),
                    Err(error) => { ui.set_ai_web_settings_status(error.into()); return; }
                }
            };
            let key = ui.get_ai_brave_api_key();
            if provider == "brave" && (key.is_empty() || key.len() > 8192 || !key.bytes().all(|b| b.is_ascii_graphic())) {
                ui.set_ai_web_settings_status("Enter a valid Brave Search API key (1–8192 ASCII graphic characters).".into()); return;
            }
            let Some(path) = path.as_deref() else {
                ui.set_ai_web_settings_status("AI settings could not be loaded; saved preferences were not changed.".into());
                return;
            };
            let mut store = store.borrow_mut();
            // Keep the protected bytes so a failed settings save can restore
            // the prior credential exactly, including the empty/absent case.
            let previous_key_file = match snapshot_brave_key_file(&brave_key_path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    ui.set_ai_web_settings_status("Could not read saved Brave Search settings.".into());
                    return;
                }
            };
            let previous_key = brave_key.borrow().clone();
            if let Err(_) = ai_chat::save_brave_search_key(&brave_key_path, if provider == "brave" { key.as_str() } else { "" }) {
                ui.set_ai_web_settings_status("Could not save Brave Search API key.".into()); return;
            }
            *brave_key.borrow_mut() = if provider == "brave" { key.to_string() } else { String::new() };
            let old_provider = std::mem::replace(&mut store.web_search_provider, provider.to_owned());
            let previous = std::mem::replace(&mut store.web_search_endpoint, saved);
            if store.save(path).is_err() {
                store.web_search_provider = old_provider;
                store.web_search_endpoint = previous;
                let restore_key = rollback_brave_key_file(&brave_key_path, previous_key_file.as_deref());
                *brave_key.borrow_mut() = previous_key;
                ui.set_ai_web_settings_status(if restore_key.is_ok() {
                    "Could not save search settings; previous key was restored.".into()
                } else {
                    "Could not save search settings or restore the previous key file.".into()
                });
                return;
            }
            ui.set_ai_web_endpoint(store.web_search_endpoint.as_str().into());
            ui.set_ai_web_destination(store.web_search_endpoint.as_str().into());
            reset_search_draft(&ui);
            ui.set_ai_web_settings_status(if provider == "" { "Web search disabled".into() } else if provider == "brave" { "Brave Search saved · not contacted".into() } else { "SearXNG saved · not contacted".into() });
        });
    }
    {
        let weak = ui.as_weak();
        let work = Rc::clone(&work);
        ui.on_ai_web_provider_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_ai_provider_local() { return; }
            reset_search_draft(&ui);
            if let Some(Request::Chat { stop, searching: Some(searching), .. }) = work.borrow().as_ref()
                && searching.load(Ordering::Acquire)
            {
                stop.store(true, Ordering::Release);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_ai_web_open_source(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_ai_provider_local() { return; }
            let Some(source) = usize::try_from(index).ok().and_then(|index| ui.get_ai_web_sources().row_data(index)) else { return };
            if let Err(error) = utilities::open_external_url(source.link.as_str()) {
                ui.set_ai_local_status(error.into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let selected = Rc::clone(&selected);
        ui.on_ai_history_filter(move || {
            if let Some(ui) = weak.upgrade() {
                publish_history(&ui, &store.borrow(), *selected.borrow());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let work = Rc::clone(&work);
        let start_polling = Rc::clone(&start_polling);
        let stop_polling = Rc::clone(&stop_polling);
        let path = path.clone();
        let api_key_path = api_key_path.clone();
        ui.on_ai_save_connection(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if has_user_work(&*work.borrow()) {
                return;
            }
            match read_connection(&ui) {
                Ok(connection) => {
                    let key_to_save = if connection.use_key {
                        connection.api_key.as_str()
                    } else {
                        ""
                    };
                    if let Err(error) = ai_chat::save_api_key(&api_key_path, key_to_save) {
                        ui.set_ai_local_status(
                            format!("Could not securely save the API key: {error}").into(),
                        );
                        return;
                    }
                    work.borrow_mut().take();
                    let success = if !connection.use_key {
                        "Connection saved"
                    } else if connection.api_key.is_empty() {
                        "Connection saved · API key uses DARKBOARD_AI_API_KEY"
                    } else {
                        "Connection saved · API key encrypted for this Windows account"
                    };
                    ui.set_ai_endpoint(connection.endpoint.clone().into());
                    ui.set_ai_active_model(connection.model.clone().into());
                    ui.set_ai_model(connection.model.clone().into());
                    if !ui.get_ai_has_selection() {
                        ui.set_ai_chat_endpoint(connection.endpoint.clone().into());
                    }
                    store.borrow_mut().connection = connection.clone();
                    save(&ui, &store.borrow(), path.as_deref(), success);
                    start_local_probe(&ui, &work, &connection);
                    if work.borrow().is_some() {
                        start_polling();
                    } else {
                        stop_polling();
                    }
                }
                Err(error) => ui.set_ai_local_status(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let selected = Rc::clone(&selected);
        let path = path.clone();
        ui.on_ai_tools_setting_changed(move |enabled| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Some(index) = *selected.borrow() else {
                return;
            };
            let mut store = store.borrow_mut();
            let Some(chat) = store.chats.get_mut(index) else {
                return;
            };
            chat.tools_enabled = enabled;
            let status = if enabled {
                "Read-only tools enabled for this chat"
            } else {
                "Read-only tools disabled for this chat"
            };
            save(&ui, &store, path.as_deref(), status);
        });
    }
    {
        let weak = ui.as_weak();
        let work = Rc::clone(&work);
        let retry = Rc::clone(&retry);
        let attachment_store = Arc::clone(&attachment_store);
        ui.on_ai_retry(move || {
            if has_user_work(&*work.borrow()) {
                return;
            }
            let Some(payload) = retry.borrow().clone() else {
                return;
            };
            let Ok(mut current) = attachment_store.lock() else {
                if let Some(ui) = weak.upgrade() {
                    ui.set_ai_local_status("Could not restore the failed request attachments.".into());
                }
                return;
            };
            current.clear();
            current.extend(payload.attachments.iter().cloned());
            drop(current);
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let preview = darkboard_poc::ai_attachments::context_preview(&payload.attachments);
            ui.set_ai_local_draft(payload.draft.into());
            ui.set_ai_attachment_text(darkboard_poc::ai_attachments::summary(&payload.attachments).into());
            ui.set_ai_attachment_preview(preview.clone().into());
            ui.set_ai_context_preview_open(!preview.is_empty());
            ui.invoke_ai_send();
        });
    }
    {
        let weak = ui.as_weak();
        let work = Rc::clone(&work);
        let store = Rc::clone(&store);
        let notify = Rc::clone(&notify);
        let start_polling = Rc::clone(&start_polling);
        let stop_polling = Rc::clone(&stop_polling);
        ui.on_ai_discover(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if has_user_work(&*work.borrow()) {
                return;
            }
            work.borrow_mut().take();
            stop_polling();
            let connection = match read_connection(&ui) {
                Ok(connection) => connection,
                Err(error) => {
                    ui.set_ai_local_status(error.into());
                    return;
                }
            };
            let saved_connection = {
                let store = store.borrow();
                let saved = &store.connection;
                saved.endpoint == connection.endpoint && saved.use_key == connection.use_key
                    && saved.api_key == connection.api_key
            };
            let (tx, rx) = mpsc::channel();
            if let Err(error) =
                thread::Builder::new()
                    .name("ai-model-list".into())
                    .spawn(move || {
                        let _ = tx.send(ai_chat::discover(&connection));
                    })
            {
                ui.set_ai_local_status(error.to_string().into());
                notify("ai-local-error", "Local AI error · open AI for details");
                return;
            }
            *work.borrow_mut() = Some(Request::Discover { done: rx, saved_connection });
            ui.set_ai_discovering(true);
            ui.set_ai_models(ModelRc::default());
            ui.set_ai_local_status("Looking for models…".into());
            start_polling();
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let selected = Rc::clone(&selected);
        let work = Rc::clone(&work);
        let retry = Rc::clone(&retry);
        ui.on_ai_select_chat(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if matches!(*work.borrow(), Some(Request::Chat { .. })) {
                return;
            }
            let store = store.borrow();
            let index = usize::try_from(index)
                .ok()
                .filter(|index| *index < store.chats.len());
            if *selected.borrow() != index || index.is_none() {
                local_conversation_changed(&ui);
                reset_search_draft(&ui);
                clear_sources(&ui);
                *selected.borrow_mut() = index;
                retry.borrow_mut().take();
                publish_history(&ui, &store, index);
                publish_messages(&ui, &store, index);
                ui.set_ai_local_status("".into());
                ui.set_ai_retry_available(false);
                ui.set_ai_failed_reply("".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let selected = Rc::clone(&selected);
        let work = Rc::clone(&work);
        let retry = Rc::clone(&retry);
        let path = path.clone();
        ui.on_ai_delete_chat(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if matches!(*work.borrow(), Some(Request::Chat { .. })) {
                return;
            }
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let mut store = store.borrow_mut();
            if index >= store.chats.len() {
                return;
            }
            let current = *selected.borrow();
            if current == Some(index) {
                local_conversation_changed(&ui);
            }
            store.chats.remove(index);
            let next_selected = current.and_then(|selected| {
                if selected == index {
                    None
                } else if selected > index {
                    Some(selected - 1)
                } else {
                    Some(selected)
                }
            });
            *selected.borrow_mut() = next_selected;
            reset_search_draft(&ui);
            clear_sources(&ui);
            retry.borrow_mut().take();
            publish_history(&ui, &store, next_selected);
            publish_messages(&ui, &store, next_selected);
            ui.set_ai_retry_available(false);
            ui.set_ai_failed_reply("".into());
            save(&ui, &store, path.as_deref(), "Chat deleted");
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&store);
        let brave_key = Rc::clone(&brave_key);
        let selected = Rc::clone(&selected);
        let work = Rc::clone(&work);
        let attachment_store = Arc::clone(&attachment_store);
        let retry = Rc::clone(&retry);
        let notify = Rc::clone(&notify);
        let tool_context = Rc::clone(&tool_context);
        let start_polling = Rc::clone(&start_polling);
        ui.on_ai_send(move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_ai_provider_local() || has_user_work(&*work.borrow()) { return; }
            let wants_search = ui.get_ai_web_enabled();
            let draft = ui.get_ai_local_draft();
            let prompt = draft.trim();
            if prompt.is_empty() && !attachment_store.lock().is_ok_and(|items| !items.is_empty()) { return; }
            if prompt.len() > ai_chat::MAX_MESSAGE_BYTES {
                ui.set_ai_local_status("This message is too long. Shorten it before sending.".into());
                return;
            }
            let request_prompt = if prompt.is_empty() {
                "Please review the attached files.".to_string()
            } else {
                prompt.to_string()
            };
            let tools_enabled = ui.get_ai_tools_enabled();
            let connection = store.borrow().connection.clone();
            if connection.model.is_empty() {
                ui.set_ai_config_open(true);
                ui.set_ai_local_status("Choose or enter a model ID and save the connection.".into());
                return;
            }
            if !matches!(read_connection(&ui), Ok(ref current) if current.endpoint == connection.endpoint && current.model == connection.model && current.use_key == connection.use_key && current.api_key == connection.api_key) {
                ui.set_ai_config_open(true);
                ui.set_ai_local_status("Save the connection changes before sending.".into());
                return;
            }
            let store_ref = store.borrow();
            let chat = selected.borrow().and_then(|index| store_ref.chats.get(index));
            if let Some(chat) = chat {
                if chat.endpoint != connection.endpoint || chat.model != connection.model {
                    ui.set_ai_local_status("Start a new chat when changing the endpoint or model.".into());
                    return;
                }
            } else if store_ref.chats.len() >= ai_chat::MAX_CHATS {
                ui.set_ai_local_status("Delete a saved chat before starting another (16 chat limit).".into());
                return;
            }
            let search = if wants_search {
                let provider: Box<dyn SearchProvider> = match store_ref.web_search_provider.as_str() {
                    "searxng" => { let endpoint = match Endpoint::parse(&store_ref.web_search_endpoint) { Ok(endpoint) => endpoint, Err(error) => { ui.set_ai_local_status(error.into()); return; } }; Box::new(SearXNGProvider::new(endpoint)) },
                    "brave" => { let key = brave_key.borrow().clone(); match BraveProvider::new(BraveEndpoint::default(), key, None) { Ok(provider) => Box::new(provider), Err(error) => { ui.set_ai_local_status(error.into()); return; } } },
                    _ => { ui.set_ai_local_status("The selected web search provider is not available.".into()); return; }
                };
                let query = match Query::parse(prompt) {
                    Ok(query) => query,
                    Err(error) => {
                        ui.set_ai_local_status(format!("{error} Uncheck Search the web to send without searching.").into());
                        return;
                    }
                };
                let provider_name = if store_ref.web_search_provider == "brave" { "Brave Search" } else { "SearXNG" };
                Some((provider, query, provider_name))
            } else { None };
            let attachments = attachment_store.lock().map(|items| items.clone()).unwrap_or_default();
            if prompt.is_empty() && attachments.is_empty() { return; }
            let display_prompt = if attachments.is_empty() {
                request_prompt.clone()
            } else {
                let attached_names = attachments.iter().map(|item| item.name.as_str()).collect::<Vec<_>>().join(" · ");
                format!("{request_prompt}\n[Attached: {attached_names}]")
            };
            let mut messages = Vec::new();
            if let Some(chat) = chat {
                let mut bytes = request_prompt.len();
                for turn in chat.messages.rchunks_exact(2).take((ai_chat::MAX_MESSAGES - 2) / 2) {
                    bytes += turn.iter().map(|message| message.content.len()).sum::<usize>();
                    if bytes > 192 * 1024 { break; }
                    messages.push(turn[1].clone());
                    messages.push(turn[0].clone());
                }
                messages.reverse();
            }
            messages.push(Message { role: Role::User, content: request_prompt });
            retry.borrow_mut().take();
            clear_sources(&ui);
            ui.set_ai_retry_available(false);
            ui.set_ai_failed_reply("".into());
            let (tx, done) = mpsc::channel();
            let reply = Arc::new(Mutex::new(String::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let tool_status = Arc::new(Mutex::new(String::new()));
            let worker_reply = Arc::clone(&reply);
            let worker_stop = Arc::clone(&stop);
            let worker_tool_status = Arc::clone(&tool_status);
            let worker_attachments = attachments.clone();
            let worker_tool_context = if tools_enabled { tool_context() } else { ToolContext::default() };
            let searching = search.as_ref().map(|_| Arc::new(AtomicBool::new(true)));
            let worker_searching = searching.clone();
            if let Err(error) = thread::Builder::new().name("ai-model-chat".into()).spawn(move || {
                let sources = if let Some((provider, query, provider_name)) = search {
                    match provider.search(&query, &worker_stop) {
                        Ok(results) if !results.is_empty() => Some(SearchEvidence {
                            results,
                            query: query.as_str().to_owned(),
                            captured_at: darkboard_poc::home::local_time_label(),
                            provider: provider_name.to_owned(),
                        }),
                        result => {
                            let error = result.err().unwrap_or_else(|| "No usable web results.".into());
                            let _ = tx.send(ChatOutcome::SearchFailed(error));
                            return;
                        }
                    }
                } else { None };
                let web_context = sources.as_ref().map(|sources| ai_web_search::model_context(&sources.results));
                if let Some(searching) = worker_searching {
                    searching.store(false, Ordering::Release);
                }
                if worker_stop.load(Ordering::Acquire) {
                    let _ = tx.send(ChatOutcome::Model(Ok(()), None));
                    return;
                }
                let result = ai_chat::complete_with_tools(
                    &connection,
                    &messages,
                    &worker_attachments,
                    &worker_reply,
                    &worker_stop,
                    tools_enabled,
                    worker_tool_context,
                    Some(worker_tool_status.as_ref()),
                    web_context.as_deref(),
                );
                let _ = tx.send(ChatOutcome::Model(result, sources));
            }) {
                ui.set_ai_local_status(error.to_string().into());
                notify("ai-local-error", "Local AI error · open AI for details");
                return;
            }
            *work.borrow_mut() = Some(Request::Chat {
                done,
                searching,
                reply,
                stop,
                tool_status,
                tools_enabled,
                prompt: display_prompt.clone(),
                draft: draft.to_string(),
                attachments,
            });
            start_polling();
            ui.set_ai_pending_prompt(display_prompt.into());
            ui.set_ai_partial_reply("".into());
            ui.set_ai_web_searching(wants_search);
            ui.set_ai_local_busy(true);
            ui.set_ai_local_status(if wants_search { "Searching the web…".into() } else { "Generating…".into() });
        });
    }
    {
        let weak = ui.as_weak();
        let work = Rc::clone(&work);
        ui.on_ai_stop(move || {
            if let Some(Request::Chat { stop, .. }) = work.borrow().as_ref() {
                stop.store(true, Ordering::Relaxed);
                if let Some(ui) = weak.upgrade() {
                    ui.set_ai_local_status("Stopping…".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_ai_copy(move |message| {
            if let Some(ui) = weak.upgrade() {
                crate::ai_copy::copy(&ui, crate::ai_copy::Provider::Local, message);
            }
        });
    }

    let initial_work = work.borrow().is_some();
    let weak = ui.as_weak();
    let attachment_store_for_poll = Arc::clone(&attachment_store);
    let retry_for_poll = Rc::clone(&retry);
    let poll_timer_weak = Rc::downgrade(&poll_timer);
    let poll = Rc::new(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let mut work = work.borrow_mut();
        match work.as_ref() {
            Some(Request::Probe { done }) => {
                let result = match done.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => return,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Err("The local model check stopped unexpectedly.".into())
                    }
                };
                *work = None;
                if let Some(timer) = poll_timer_weak.upgrade() {
                    timer.stop();
                }
                match result {
                    Ok(models) => {
                        let selected_model = ui.get_ai_active_model();
                        let model_list_status = if models.is_empty() {
                            "server responded without a model list"
                        } else if models
                            .iter()
                            .any(|model| model.as_str() == selected_model.as_str())
                        {
                            "selected model is listed"
                        } else {
                            "server responded; selected model was not listed"
                        };
                        ui.set_ai_connection_state("responded".into());
                        ui.set_ai_local_status(
                            format!("Local model connection checked · {model_list_status}").into(),
                        );
                    }
                    Err(error) => {
                        ui.set_ai_connection_state("failed".into());
                        ui.set_ai_local_status(
                            format!("Could not verify the local model connection: {error}").into(),
                        );
                    }
                }
            }
            Some(Request::Discover { done, saved_connection }) => {
                let saved_connection = *saved_connection;
                let result = match done.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => return,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Err("Model discovery stopped unexpectedly.".into())
                    }
                };
                *work = None;
                if let Some(timer) = poll_timer_weak.upgrade() {
                    timer.stop();
                }
                ui.set_ai_discovering(false);
                if saved_connection {
                    ui.set_ai_connection_state(if result.is_ok() { "responded" } else { "failed" }.into());
                }
                match result {
                    Ok(models) => {
                        ui.set_ai_local_status(if models.is_empty() {
                            "No models found. Load a model on the server or enter its ID manually."
                                .into()
                        } else {
                            format!("Found {} models", models.len()).into()
                        });
                        ui.set_ai_models(ModelRc::new(VecModel::from_iter(
                            models.into_iter().map(slint::SharedString::from),
                        )));
                    }
                    Err(error) => {
                        ui.set_ai_local_status(
                            format!("{error} You can enter the model ID manually.").into(),
                        );
                        notify("ai-local-error", "Local AI error · open AI for details");
                    }
                }
            }
            Some(Request::Chat {
                done,
                searching,
                reply,
                stop,
                tool_status,
                tools_enabled,
                prompt,
                draft,
                attachments,
            }) => {
                let tools_enabled = *tools_enabled;
                let result = match done.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => {
                        if let Some(searching) = searching {
                            if searching.load(Ordering::Acquire) { return; }
                            if ui.get_ai_web_searching() {
                                ui.set_ai_web_searching(false);
                                if !stop.load(Ordering::Acquire) {
                                    ui.set_ai_local_status("Generating from web results…".into());
                                }
                            }
                        }
                        if let Ok(reply) = reply.try_lock() {
                            if !stop.load(Ordering::Relaxed)
                                && reply.as_str() != ui.get_ai_partial_reply().as_str()
                            {
                                ui.set_ai_partial_reply(reply.as_str().into());
                            }
                        }
                        if tools_enabled {
                            if let Ok(status) = tool_status.try_lock() {
                                if !status.trim().is_empty() {
                                    ui.set_ai_local_status(status.as_str().into());
                                }
                            }
                        }
                        return;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        ChatOutcome::Model(Err("The model worker stopped unexpectedly.".into()), None)
                    }
                };
                let used_search = searching.is_some();
                let (result, sources, search_failed) = match result {
                    ChatOutcome::SearchFailed(error) => (Err(error), None, true),
                    ChatOutcome::Model(result, sources) => (result, sources, false),
                };
                let answer = reply.lock().map(|reply| reply.clone()).unwrap_or_default();
                let tool_trace = tool_status
                    .lock()
                    .map(|status| status.clone())
                    .unwrap_or_default();
                let stopped = stop.load(Ordering::Relaxed);
                let prompt = prompt.clone();
                let draft = draft.clone();
                let attachments = attachments.clone();
                let succeeded = !stopped && result.is_ok();
                if !stopped && !search_failed {
                    ui.set_ai_connection_state(if succeeded { "responded" } else { "failed" }.into());
                }
                *work = None;
                if let Some(timer) = poll_timer_weak.upgrade() {
                    timer.stop();
                }
                ui.set_ai_local_busy(false);
                ui.set_ai_web_searching(false);
                ui.set_ai_pending_prompt("".into());
                ui.set_ai_partial_reply("".into());
                let status = if stopped {
                    "Stopped".to_string()
                } else {
                    match result {
                        Ok(()) => {
                            notify("ai-local-completion", "Local AI reply ready");
                            if tool_trace.trim().is_empty() {
                                "Reply complete".to_string()
                            } else {
                                format!("Reply complete · {tool_trace}")
                            }
                        }
                        Err(error) => {
                            if !search_failed { notify("ai-local-error", "Local AI error · open AI for details"); }
                            error
                        }
                    }
                };
                if search_failed && !stopped {
                    ui.set_ai_local_status(format!("{status} Nothing was sent to the model. Edit your message or uncheck Search the web, then Send.").into());
                    return;
                }
                if !succeeded || answer.trim().is_empty() {
                    if !used_search {
                        *retry_for_poll.borrow_mut() = Some(RetryPayload {
                            draft: draft.clone(),
                            attachments,
                        });
                        ui.set_ai_retry_available(true);
                    }
                    ui.set_ai_failed_reply(answer.into());
                    ui.set_ai_local_draft(draft.into());
                    ui.set_ai_local_status(status.into());
                    return;
                }
                reset_search_draft(&ui);
                retry_for_poll.borrow_mut().take();
                if let Some(sources) = sources {
                    ui.set_ai_web_sources_label(format!("Sources · {} · {}", sources.provider, sources.captured_at).into());
                    ui.set_ai_web_sources_query(sources.query.into());
                    ui.set_ai_web_sources(ModelRc::new(VecModel::from_iter(sources.results.into_iter().enumerate().map(|(index, source)| AiSourceRow {
                        title: format!("[S{}] {}", index + 1, source.title).into(),
                        link: source.url.into(),
                    }))));
                }
                ui.set_ai_retry_available(false);
                ui.set_ai_failed_reply("".into());
                if succeeded {
                    if let Ok(mut items) = attachment_store_for_poll.lock() {
                        items.clear();
                    }
                    ui.set_ai_attachment_text("".into());
                    ui.set_ai_attachment_preview("".into());
                    ui.set_ai_context_preview_open(false);
                    ui.set_ai_local_draft("".into());
                }
                let mut store = store.borrow_mut();
                let mut selected = selected.borrow_mut();
                let mut chat = if let Some(index) = *selected {
                    store.chats.remove(index)
                } else {
                    // The first reply selects a new conversation. Reordering
                    // an existing chat to the front keeps the same context.
                    local_conversation_changed(&ui);
                    Chat {
                        title: prompt
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(56)
                            .collect(),
                        endpoint: store.connection.endpoint.clone(),
                        model: store.connection.model.clone(),
                        tools_enabled,
                        messages: vec![],
                    }
                };
                chat.messages.push(Message {
                    role: Role::User,
                    content: prompt,
                });
                chat.messages.push(Message {
                    role: Role::Assistant,
                    content: answer,
                });
                if chat.messages.len() > ai_chat::MAX_MESSAGES {
                    chat.messages
                        .drain(..chat.messages.len() - ai_chat::MAX_MESSAGES);
                }
                store.chats.insert(0, chat);
                *selected = Some(0);
                publish_history(&ui, &store, *selected);
                publish_messages(&ui, &store, *selected);
                save(&ui, &store, path.as_deref(), &status);
            }
            None => {}
        }
    });
    *poll_callback.borrow_mut() = Some(poll);
    if initial_work {
        start_polling();
    }
    poll_timer
}

fn snapshot_brave_key_file(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(ai_chat::MAX_PROTECTED_KEY_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > ai_chat::MAX_PROTECTED_KEY_FILE_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "saved key file exceeds its size limit"));
    }
    Ok(Some(bytes))
}

fn rollback_brave_key_file(path: &Path, previous: Option<&[u8]>) -> std::io::Result<()> {
    match previous {
        Some(bytes) => restore_brave_key_file(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn restore_brave_key_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let temporary = path.with_extension(format!("rollback.{}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

fn read_connection(ui: &AppWindow) -> Result<Connection, String> {
    let mut connection = Connection {
        endpoint: ui.get_ai_endpoint().into(),
        model: ui.get_ai_model().into(),
        use_key: ui.get_ai_use_key(),
        api_key: ui.get_ai_api_key().into(),
    };
    connection.validate()?;
    Ok(connection)
}

#[cfg(all(test, feature = "renderer-software"))]
mod tests {
    use super::*;
    use slint::platform::{self, software_renderer::MinimalSoftwareWindow};
    use std::{fs, io::{Read, Write}, net::TcpListener, time::Instant};

    #[test]
    fn key_snapshot_is_bounded_and_preserves_oversized_file() {
        let dir = std::env::temp_dir().join(format!("darkboard-key-snapshot-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        assert!(snapshot_brave_key_file(&path).unwrap().is_none());
        let bytes = vec![42; ai_chat::MAX_PROTECTED_KEY_FILE_BYTES as usize];
        fs::write(&path, &bytes).unwrap();
        assert_eq!(snapshot_brave_key_file(&path).unwrap(), Some(bytes.clone()));
        let mut oversized = bytes;
        oversized.push(42);
        fs::write(&path, &oversized).unwrap();
        assert_eq!(snapshot_brave_key_file(&path).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), oversized);
        assert!(snapshot_brave_key_file(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn key_rollback_restores_present_and_absent_snapshots_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("darkboard-key-rollback-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        fs::write(&path, b"prior protected bytes").unwrap();
        let previous = snapshot_brave_key_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        rollback_brave_key_file(&path, previous.as_deref()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"prior protected bytes");
        rollback_brave_key_file(&path, None).unwrap();
        assert!(!path.exists());
        rollback_brave_key_file(&path, None).unwrap();
        assert!(rollback_brave_key_file(&dir, None).is_err());
        assert!(rollback_brave_key_file(&dir.join("missing").join("key"), Some(b"prior")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    struct Headless;
    impl platform::Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }

    fn fixture(listener: TcpListener, responses: &'static [&'static str]) -> mpsc::Receiver<String> {
        let (send, receive) = mpsc::channel();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            for response in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0; 4096];
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]);
                        let content_len: usize = head.lines().filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, value)| value.trim().parse().unwrap());
                        if request.len() >= end + 4 + content_len { break; }
                    }
                }
                send.send(String::from_utf8(request).unwrap()).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        receive
    }

    #[test]
    fn send_uses_composer_text_for_search_without_forwarding_attachments() {
        platform::set_platform(Box::new(Headless)).unwrap();
        let model = TcpListener::bind("127.0.0.1:0").unwrap();
        let search = TcpListener::bind("127.0.0.1:0").unwrap();
        let connection = Connection {
            endpoint: format!("http://{}/v1", model.local_addr().unwrap()),
            model: "fixture".into(),
            ..Connection::default()
        };
        let endpoint = format!("http://{}", search.local_addr().unwrap());
        let model_requests = fixture(model, &[
            r#"{"data":[{"id":"fixture"}]}"#,
            r#"{"choices":[{"message":{"content":"Plain answer"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"message":{"content":"Fixture answer [S1]"},"finish_reason":"stop"}]}"#,
        ]);
        let search_requests = fixture(search, &[
            r#"{"results":[{"title":"Lidl store finder","url":"https://example.com/stores","content":"Find a supermarket"}]}"#,
            r#"{"results":[{"title":"Fixture source","url":"https://example.com/reference","content":"Fixture evidence for the approved lookup"}]}"#,
        ]);
        let path = std::env::temp_dir().join(format!("darkboard-web-fixture-{}", std::process::id())).join("ai-chat.json");
        Store { connection, web_search_endpoint: endpoint, ..Store::default() }.save(&path).unwrap();
        let ui = AppWindow::new().unwrap();
        #[cfg(feature = "ai-voice")]
        let voice_invalidations = {
            let count = Rc::new(std::cell::Cell::new(0));
            let observed = Rc::clone(&count);
            ui.global::<crate::VoiceDictation>()
                .on_invalidate(move || observed.set(observed.get() + 1));
            count
        };
        let attachments = Arc::new(Mutex::new(Vec::new()));
        let _poll = install_at(&ui, Arc::clone(&attachments), Rc::new(|_, _| {}), Rc::new(ToolContext::default), path.clone());
        let wait_for_reply = || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while ui.get_ai_local_busy() && Instant::now() < deadline {
                platform::update_timers_and_animations();
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!ui.get_ai_local_busy(), "{}", ui.get_ai_local_status());
        };
        assert!(model_requests.recv_timeout(Duration::from_secs(2)).unwrap().contains("GET /v1/models"));
        assert!(!ui.get_ai_web_enabled());
        ui.set_ai_local_draft("Earlier private message".into());
        ui.invoke_ai_send();
        assert!(model_requests.recv_timeout(Duration::from_secs(3)).unwrap().contains("Earlier private message"));
        wait_for_reply();
        assert!(search_requests.try_recv().is_err());
        #[cfg(feature = "ai-voice")]
        assert_eq!(voice_invalidations.get(), 1);

        attachments.lock().unwrap().push(Attachment::text("private.txt", "Private attachment evidence"));
        ui.set_ai_local_draft("approved café".into());
        ui.set_ai_web_enabled(true);
        assert_eq!(ui.get_ai_local_draft(), "approved café");
        assert!(search_requests.try_recv().is_err());
        ui.invoke_ai_send();
        let request = search_requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(request.split_once("\r\n\r\n").unwrap().1, "q=approved+caf%C3%A9&format=json");
        assert!(!request.to_lowercase().contains("authorization:"));
        wait_for_reply();
        assert!(ui.get_ai_web_enabled());
        assert!(ui.get_ai_local_status().contains("don't match your query"));
        assert!(ui.get_ai_local_status().contains("Nothing was sent to the model."));
        assert_eq!(ui.get_ai_local_draft(), "approved café");
        assert!(model_requests.try_recv().is_err());

        ui.set_ai_local_draft("approved retry".into());
        ui.invoke_ai_send();
        let request = search_requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(request.split_once("\r\n\r\n").unwrap().1, "q=approved+retry&format=json");
        let outbound = model_requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(outbound.contains("approved retry"));
        assert!(outbound.contains("Earlier private message"));
        assert!(outbound.contains("Private attachment evidence"));
        assert_eq!(outbound.matches("Fixture evidence").count(), 1);
        wait_for_reply();
        assert!(!ui.get_ai_web_enabled());
        assert_eq!(ui.get_ai_web_sources().row_count(), 1, "{}", ui.get_ai_local_status());
        assert_eq!(ui.get_ai_web_sources_query(), "approved retry");
        assert!(!ui.get_ai_web_sources_open());
        assert!(!ui.get_ai_web_sources_dismissed());
        assert!(!ui.get_ai_web_searching());
        let answer = ui.get_ai_messages().row_data(3).unwrap();
        assert!(!answer.user);
        assert_eq!(answer.body, "Fixture answer [S1]");
        let history = fs::read_to_string(&path).unwrap();
        assert!(history.contains("Fixture answer"));
        assert!(!history.contains("Fixture evidence") && !history.contains("Private attachment evidence"));
        #[cfg(feature = "ai-voice")]
        {
            assert_eq!(voice_invalidations.get(), 1);
            ui.invoke_ai_select_chat(0);
            assert_eq!(voice_invalidations.get(), 1);
            ui.invoke_ai_select_chat(-1);
            assert_eq!(voice_invalidations.get(), 2);
            ui.invoke_ai_select_chat(0);
            assert_eq!(voice_invalidations.get(), 3);
            ui.invoke_ai_delete_chat(0);
            assert_eq!(voice_invalidations.get(), 4);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
