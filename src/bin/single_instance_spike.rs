#![cfg(windows)]

use std::{
    env,
    process::Command,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0},
    System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
        WaitForSingleObject,
    },
};

const NAME_PREFIX: &str = "Local\\Darkboard-Rust";

struct InstanceBroker {
    mutex: usize,
    event: usize,
}

enum AcquireResult {
    Owner(InstanceBroker),
    Existing,
}

impl Drop for InstanceBroker {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.event as _);
            CloseHandle(self.mutex as _);
        }
    }
}

fn main() -> Result<(), String> {
    match env::args().nth(1).as_deref() {
        Some("--second") => {
            InstanceBroker::activate_existing()?;
            println!("single-instance-spike: activation sent");
            Ok(())
        }
        Some("--self-test") => self_test(),
        Some(value) => {
            let seconds = value
                .parse::<u64>()
                .map_err(|error| format!("invalid duration: {error}"))?;
            hold_owner(seconds)
        }
        None => hold_owner(5),
    }
}

fn self_test() -> Result<(), String> {
    let broker = match InstanceBroker::acquire()? {
        AcquireResult::Owner(broker) => broker,
        AcquireResult::Existing => {
            return Err("self-test found another owner; stop it before retrying".to_string());
        }
    };
    let activations = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let listener = spawn_listener(&broker, Arc::clone(&activations), Arc::clone(&stop));

    let executable = env::current_exe().map_err(|error| error.to_string())?;
    let child = Command::new(executable)
        .arg("--second")
        .status()
        .map_err(|error| format!("failed to launch second instance: {error}"));
    let child = match child {
        Ok(child) => child,
        Err(error) => {
            stop_listener(&broker, &stop, listener)?;
            return Err(error);
        }
    };
    if !child.success() {
        stop_listener(&broker, &stop, listener)?;
        return Err(format!("second instance exited with {child}"));
    }

    if let Err(error) = wait_for_count(&activations, 1) {
        stop_listener(&broker, &stop, listener)?;
        return Err(error);
    }
    stop_listener(&broker, &stop, listener)?;

    let count = activations.load(Ordering::Acquire);
    if count != 1 {
        return Err(format!("expected exactly one activation, observed {count}"));
    }
    println!("single-instance-spike: self-test passed; activations={count}");
    Ok(())
}

fn hold_owner(seconds: u64) -> Result<(), String> {
    let broker = match InstanceBroker::acquire()? {
        AcquireResult::Owner(broker) => broker,
        AcquireResult::Existing => {
            InstanceBroker::activate_existing()?;
            println!("single-instance-spike: existing owner activated");
            return Ok(());
        }
    };
    let activations = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let listener = spawn_listener(&broker, Arc::clone(&activations), Arc::clone(&stop));

    println!(
        "single-instance-spike: owner active for {seconds}s; activation event is user/session scoped"
    );
    thread::sleep(Duration::from_secs(seconds));
    stop_listener(&broker, &stop, listener)?;
    println!(
        "single-instance-spike: stopped; activations={}",
        activations.load(Ordering::Acquire)
    );
    Ok(())
}

impl InstanceBroker {
    fn acquire() -> Result<AcquireResult, String> {
        let (mutex_name, event_name) = object_names();
        let mutex = unsafe { CreateMutexW(null_mut(), 0, mutex_name.as_ptr()) };
        if mutex.is_null() {
            return Err(last_error("CreateMutexW"));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(mutex);
            }
            return Ok(AcquireResult::Existing);
        }

        let event = unsafe { CreateEventW(null_mut(), 0, 0, event_name.as_ptr()) };
        if event.is_null() {
            let error = last_error("CreateEventW");
            unsafe {
                CloseHandle(mutex);
            }
            return Err(error);
        }
        Ok(AcquireResult::Owner(Self {
            mutex: mutex as usize,
            event: event as usize,
        }))
    }

    fn activate_existing() -> Result<(), String> {
        let (_, event_name) = object_names();
        for _ in 0..20 {
            let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr()) };
            if !event.is_null() {
                let result = unsafe { SetEvent(event) };
                unsafe {
                    CloseHandle(event);
                }
                if result == 0 {
                    return Err(last_error("SetEvent"));
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }
        Err(last_error("OpenEventW"))
    }
}

fn spawn_listener(
    broker: &InstanceBroker,
    activations: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<Result<(), String>> {
    let event = broker.event;
    thread::spawn(move || {
        loop {
            let result = unsafe { WaitForSingleObject(event as _, INFINITE) };
            if result != WAIT_OBJECT_0 {
                return Err(format!("WaitForSingleObject returned {result}"));
            }
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            activations.fetch_add(1, Ordering::AcqRel);
        }
    })
}

fn wait_for_count(activations: &AtomicU32, expected: u32) -> Result<(), String> {
    for _ in 0..40 {
        if activations.load(Ordering::Acquire) >= expected {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(format!(
        "activation listener did not observe {expected} signal(s)"
    ))
}

fn stop_listener(
    broker: &InstanceBroker,
    stop: &AtomicBool,
    listener: thread::JoinHandle<Result<(), String>>,
) -> Result<(), String> {
    stop.store(true, Ordering::Release);
    let signalled = unsafe { SetEvent(broker.event as _) };
    let result = listener
        .join()
        .map_err(|_| "activation listener panicked".to_string())?;
    result?;
    if signalled == 0 {
        return Err(last_error("SetEvent"));
    }
    Ok(())
}

fn object_names() -> (Vec<u16>, Vec<u16>) {
    let user = env::var("USERNAME")
        .unwrap_or_else(|_| "unknown-user".to_string())
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let base = format!("{NAME_PREFIX}-{user}");
    (
        wide_name(&format!("{base}-mutex")),
        wide_name(&format!("{base}-activate")),
    )
}

fn wide_name(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error(operation: &str) -> String {
    format!("{operation} failed: Win32 error {}", unsafe {
        GetLastError()
    })
}

#[cfg(not(windows))]
fn main() {
    eprintln!("single-instance-spike is Windows-only");
}
