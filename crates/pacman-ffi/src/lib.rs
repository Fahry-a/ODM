//! C ABI shim so libalpm can run ODM's downloader in-process.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_longlong, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use download::task::{Error, ProgressView, TaskState};
use download::{Ctx, ExecOptions, LogFn, Manager, Task, TaskOptions};
use scheduler::{compute, FileInput, ProgressCB, Scheduler, TaskMaker, DEFAULT_MAX_CONNECTIONS};
use transport::ProbeResult;

pub const ODM_PACMAN_FAILED: c_int = 0;
pub const ODM_PACMAN_DOWNLOADED: c_int = 1;
pub const ODM_PACMAN_NOT_MODIFIED: c_int = 2;

type ProgressFn =
    extern "C" fn(c_int, *const c_char, c_int, c_longlong, c_longlong, c_int, *mut c_void);
type LogFnC = extern "C" fn(*const c_char, *const c_char, *mut c_void);
type CompleteFn = extern "C" fn(
    c_int,
    c_int,
    c_longlong,
    c_longlong,
    c_int,
    c_longlong,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);
type CancelFn = extern "C" fn(*mut c_void) -> c_int;

#[repr(C)]
pub struct OdmPacmanFile {
    pub url: *const c_char,
    pub filename: *const c_char,
    pub mirrors: *const *const c_char,
    pub mirror_count: c_int,
    pub expected_size: c_longlong,
    pub max_size: c_longlong,
    pub if_modified_since: c_longlong,
    pub allow_resume: c_int,
    pub optional: c_int,
}

#[derive(Debug, Clone)]
struct Work {
    urls: Vec<String>,
    filename: String,
    next_url: usize,
    expected_size: i64,
    max_size: i64,
    if_modified_since: i64,
    allow_resume: bool,
    optional: bool,
    outcome: Option<Outcome>,
}

#[derive(Debug, Clone)]
struct Outcome {
    status: c_int,
    bytes_done: i64,
    total_size: i64,
    http_status: c_int,
    remote_mtime: i64,
    source_url: String,
    effective_url: String,
    error: String,
}

impl Outcome {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            status: ODM_PACMAN_FAILED,
            bytes_done: 0,
            total_size: 0,
            http_status: 0,
            remote_mtime: -1,
            source_url: String::new(),
            effective_url: String::new(),
            error: error.into(),
        }
    }

    fn not_modified(url: &str, probe: &ProbeResult) -> Self {
        Self {
            status: ODM_PACMAN_NOT_MODIFIED,
            bytes_done: 0,
            total_size: probe.total_size,
            http_status: probe.status_code as c_int,
            remote_mtime: probe.last_modified,
            source_url: url.to_string(),
            effective_url: url.to_string(),
            error: String::new(),
        }
    }
}

enum Event {
    Log(String, String),
    Progress(usize, ProgressView),
    Total(i32),
    Complete(usize, Outcome),
    Done,
}

struct BatchResult {
    outcomes: Vec<Outcome>,
    optional: Vec<bool>,
}

impl BatchResult {
    fn return_code(&self) -> c_int {
        let mut downloaded = false;
        for (i, outcome) in self.outcomes.iter().enumerate() {
            if outcome.status == ODM_PACMAN_FAILED
                && !self.optional.get(i).copied().unwrap_or(false)
            {
                return -1;
            }
            downloaded |= outcome.status == ODM_PACMAN_DOWNLOADED;
        }
        if downloaded {
            0
        } else {
            1
        }
    }
}

struct Attempt {
    index: usize,
    key: String,
    task: Arc<Task>,
}

fn to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: the C contract requires a live NUL-terminated string.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn c_string(value: &str) -> CString {
    CString::new(value.replace('\0', "")).unwrap_or_default()
}

fn outcome_from_task(task: &Arc<Task>) -> Outcome {
    let snapshot = task.snapshot();
    let probe = task.probe_result().unwrap_or_default();
    let terminal = task.terminal_error();
    let success = task.state() == TaskState::Completed;
    Outcome {
        status: if success {
            if probe.not_modified {
                ODM_PACMAN_NOT_MODIFIED
            } else {
                ODM_PACMAN_DOWNLOADED
            }
        } else {
            ODM_PACMAN_FAILED
        },
        bytes_done: snapshot.bytes_done,
        total_size: probe.total_size,
        http_status: probe.status_code as c_int,
        remote_mtime: probe.last_modified,
        source_url: snapshot.url.clone(),
        effective_url: if probe.final_url.is_empty() {
            snapshot.url
        } else {
            probe.final_url
        },
        error: if success {
            String::new()
        } else {
            terminal
                .map(|error| error.msg)
                .unwrap_or_else(|| "download did not complete".to_string())
        },
    }
}

fn send_complete(tx: &mpsc::Sender<Event>, index: usize, outcome: Outcome) {
    let _ = tx.send(Event::Complete(index, outcome));
}

fn advance_or_finish(work: &mut Work, index: usize, error: String, tx: &mpsc::Sender<Event>) {
    work.next_url += 1;
    if work.next_url < work.urls.len() {
        let _ = tx.send(Event::Log(
            "warn".to_string(),
            format!("{error}; trying {}", work.urls[work.next_url]),
        ));
        return;
    }
    let outcome = Outcome::failed(error);
    work.outcome = Some(outcome.clone());
    send_complete(tx, index, outcome);
}

async fn probe_group(
    client: Arc<transport::Client>,
    group: Vec<(usize, String, i64)>,
    ctx: &Ctx,
) -> Result<Vec<(usize, String, Result<ProbeResult, String>)>, String> {
    let mut set = tokio::task::JoinSet::new();
    for (index, url, mtime) in group {
        let client = client.clone();
        set.spawn(async move {
            let result = client.probe_with_options(&url, mtime).await;
            (index, url, result)
        });
    }
    let mut out = Vec::new();
    loop {
        let joined = tokio::select! {
            result = set.join_next() => result,
            _ = ctx.wait() => {
                set.abort_all();
                return Err("cancelled".to_string());
            }
        };
        let Some(result) = joined else { break };
        match result {
            Ok(value) => out.push(value),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(out)
}

async fn orchestrate(
    mut work: Vec<Work>,
    manager: Arc<Manager>,
    connections: c_int,
    chunk_size: i64,
    slots: c_int,
    disable_timeout: bool,
    ctx: Ctx,
    tx: mpsc::Sender<Event>,
    dir: String,
    user_agent: String,
) -> BatchResult {
    loop {
        let pending: Vec<usize> = work
            .iter()
            .enumerate()
            .filter(|(_, item)| item.outcome.is_none())
            .map(|(index, _)| index)
            .collect();
        if pending.is_empty() {
            break;
        }

        let mut attempts = Vec::new();
        for group in pending.chunks(8) {
            let requests = group
                .iter()
                .map(|index| {
                    let item = &work[*index];
                    (
                        *index,
                        item.urls[item.next_url].clone(),
                        item.if_modified_since,
                    )
                })
                .collect();
            let probes = match probe_group(manager.client(), requests, &ctx).await {
                Ok(probes) => probes,
                Err(error) => {
                    for index in pending {
                        if work[index].outcome.is_none() {
                            let outcome = Outcome::failed(error.clone());
                            work[index].outcome = Some(outcome.clone());
                            send_complete(&tx, index, outcome);
                        }
                    }
                    let optional = work.iter().map(|item| item.optional).collect();
                    let outcomes = work
                        .into_iter()
                        .map(|item| item.outcome.unwrap_or_else(|| Outcome::failed("cancelled")))
                        .collect();
                    let _ = tx.send(Event::Done);
                    return BatchResult { outcomes, optional };
                }
            };

            for (index, url, result) in probes {
                match result {
                    Ok(probe) if probe.not_modified => {
                        let outcome = Outcome::not_modified(&probe.final_url, &probe);
                        work[index].outcome = Some(outcome.clone());
                        send_complete(&tx, index, outcome);
                    }
                    Ok(probe) => {
                        let item = &work[index];
                        let key = format!("odm-{index:03}-{}", item.next_url);
                        let task = Task::new(
                            key.clone(),
                            &url,
                            TaskOptions {
                                output_name: item.filename.clone(),
                                dir: dir.clone(),
                                retry: 3,
                                retry_wait: Duration::from_secs(2),
                                continue_: item.allow_resume,
                                chunk_size,
                                timeout: Duration::from_secs(30),
                                user_agent: user_agent.clone(),
                                profile: "odm".into(),
                                expected_size: item.expected_size,
                                max_size: item.max_size,
                                if_modified_since: item.if_modified_since,
                                no_preallocate: true,
                                disable_timeout,
                                ..Default::default()
                            },
                            manager.client(),
                            manager.limiter(),
                            None,
                        );
                        task.set_probe(Some(probe.clone()));
                        attempts.push(Attempt { index, key, task });
                    }
                    Err(error) => advance_or_finish(&mut work[index], index, error, &tx),
                }
            }
        }

        if attempts.is_empty() {
            continue;
        }

        let tasks: HashMap<String, Attempt> = attempts
            .into_iter()
            .map(|attempt| (attempt.key.clone(), attempt))
            .collect();
        let inputs: Vec<FileInput> = tasks
            .values()
            .map(|attempt| FileInput {
                url: attempt.key.clone(),
                supports_range: attempt
                    .task
                    .probe_result()
                    .map(|probe| probe.supports_range)
                    .unwrap_or(false),
            })
            .collect();
        let plan = match compute(connections, &inputs, slots, DEFAULT_MAX_CONNECTIONS) {
            Ok(plan) => plan,
            Err(error) => {
                for attempt in tasks.values() {
                    advance_or_finish(&mut work[attempt.index], attempt.index, error.clone(), &tx);
                }
                continue;
            }
        };

        let maker_tasks = Arc::new(tasks);
        let maker_map = maker_tasks.clone();
        let maker: TaskMaker = Arc::new(move |key, _| {
            maker_map
                .get(key)
                .map(|attempt| (attempt.task.clone(), 1))
                .ok_or_else(|| Error::msg("unknown task key"))
        });

        let progress_tasks = maker_tasks.clone();
        let progress_tx = tx.clone();
        let previous = Arc::new(Mutex::new(HashMap::<usize, (i32, i64, i64)>::new()));
        let prog: ProgressCB = Arc::new(move |live, _queued| {
            let total: i32 = live
                .iter()
                .filter(|view| view.state == TaskState::Active || view.state == TaskState::Retrying)
                .map(|view| view.connections)
                .sum();
            let _ = progress_tx.send(Event::Total(total));
            for view in live {
                if view.state != TaskState::Active && view.state != TaskState::Retrying {
                    continue;
                }
                let Some(attempt) = progress_tasks.get(&view.id) else {
                    continue;
                };
                let current = (view.state as i32, view.bytes_done, view.total_size);
                let mut previous = previous.lock().unwrap();
                if previous.get(&attempt.index) == Some(&current) {
                    continue;
                }
                previous.insert(attempt.index, current);
                drop(previous);
                let _ = progress_tx.send(Event::Progress(attempt.index, view));
            }
        });

        let sch = Scheduler::new_scheduler(plan, maker, Some(prog));
        let complete_tasks = maker_tasks.clone();
        let complete_tx = tx.clone();
        sch.on_complete(Arc::new(move |view| {
            let Some(attempt) = complete_tasks.get(&view.id) else {
                return;
            };
            let outcome = outcome_from_task(&attempt.task);
            if outcome.status != ODM_PACMAN_FAILED {
                send_complete(&complete_tx, attempt.index, outcome);
            }
        }));
        let _ = sch.run(&ctx).await;

        for attempt in maker_tasks.values() {
            let outcome = outcome_from_task(&attempt.task);
            if outcome.status == ODM_PACMAN_FAILED {
                advance_or_finish(&mut work[attempt.index], attempt.index, outcome.error, &tx);
            } else {
                work[attempt.index].outcome = Some(outcome);
            }
        }
    }

    let optional = work.iter().map(|item| item.optional).collect();
    let outcomes = work
        .into_iter()
        .map(|item| {
            item.outcome
                .unwrap_or_else(|| Outcome::failed("download did not run"))
        })
        .collect();
    let _ = tx.send(Event::Done);
    BatchResult { outcomes, optional }
}

fn dispatch_event(
    event: Event,
    progress_cb: Option<ProgressFn>,
    log_cb: Option<LogFnC>,
    complete_cb: Option<CompleteFn>,
    ctx: *mut c_void,
) {
    match event {
        Event::Log(level, message) => {
            if let Some(callback) = log_cb {
                let level = c_string(&level);
                let message = c_string(&message);
                callback(level.as_ptr(), message.as_ptr(), ctx);
            }
        }
        Event::Progress(index, view) => {
            if let Some(callback) = progress_cb {
                let url = c_string(&view.url);
                callback(
                    index as c_int,
                    url.as_ptr(),
                    view.state as c_int,
                    view.bytes_done,
                    view.total_size,
                    view.connections,
                    ctx,
                );
            }
        }
        Event::Total(total) => {
            if let Some(callback) = progress_cb {
                let url = c_string("");
                callback(-1, url.as_ptr(), 0, 0, 0, total, ctx);
            }
        }
        Event::Complete(index, outcome) => {
            if let Some(callback) = complete_cb {
                let source = c_string(&outcome.source_url);
                let effective = c_string(&outcome.effective_url);
                let error = c_string(&outcome.error);
                callback(
                    index as c_int,
                    outcome.status,
                    outcome.bytes_done,
                    outcome.total_size,
                    outcome.http_status,
                    outcome.remote_mtime,
                    source.as_ptr(),
                    effective.as_ptr(),
                    error.as_ptr(),
                    ctx,
                );
            }
        }
        Event::Done => {}
    }
}

unsafe fn run(
    files: *const OdmPacmanFile,
    nfiles: c_int,
    dir: *const c_char,
    connections: c_int,
    chunk_size: c_longlong,
    slots: c_int,
    user_agent: *const c_char,
    progress_cb: Option<ProgressFn>,
    log_cb: Option<LogFnC>,
    complete_cb: Option<CompleteFn>,
    cancel_cb: Option<CancelFn>,
    disable_timeout: c_int,
    ctx: *mut c_void,
    results: *mut c_int,
) -> c_int {
    if nfiles == 0 {
        return 1;
    }
    if files.is_null()
        || dir.is_null()
        || results.is_null()
        || nfiles < 0
        || connections < 1
        || slots < 1
        || chunk_size <= 0
    {
        return -1;
    }

    // SAFETY: the caller guarantees arrays of nfiles entries for this call.
    let files = unsafe { std::slice::from_raw_parts(files, nfiles as usize) };
    // SAFETY: only this thread writes results, after worker threads finish.
    let results = unsafe { std::slice::from_raw_parts_mut(results, nfiles as usize) };
    results.fill(ODM_PACMAN_FAILED);

    let dir = to_string(dir);
    let user_agent = to_string(user_agent);
    let mut work = Vec::with_capacity(files.len());
    let mut outputs = HashMap::<String, usize>::new();
    let mut output_duplicates = HashSet::new();
    for (index, file) in files.iter().enumerate() {
        let url = to_string(file.url);
        let filename = to_string(file.filename);
        let mut urls = vec![url.clone()];
        if !file.mirrors.is_null() && file.mirror_count > 0 {
            // SAFETY: mirrors points to mirror_count live C string pointers.
            let mirrors =
                unsafe { std::slice::from_raw_parts(file.mirrors, file.mirror_count as usize) };
            urls.extend(mirrors.iter().map(|pointer| to_string(*pointer)));
        }
        if url.is_empty() || filename.is_empty() || urls.iter().any(|url| url.is_empty()) {
            output_duplicates.insert(index);
        }
        if let Some(previous) = outputs.insert(filename.clone(), index) {
            output_duplicates.insert(previous);
            output_duplicates.insert(index);
        }
        work.push(Work {
            urls,
            filename,
            next_url: 0,
            expected_size: file.expected_size,
            max_size: file.max_size,
            if_modified_since: file.if_modified_since,
            allow_resume: file.allow_resume != 0,
            optional: file.optional != 0,
            outcome: None,
        });
    }
    for index in output_duplicates {
        work[index].outcome = Some(Outcome::failed(
            "invalid input or duplicate output filename",
        ));
    }

    let (tx, rx) = mpsc::channel();
    for (index, item) in work.iter().enumerate() {
        if let Some(outcome) = &item.outcome {
            send_complete(&tx, index, outcome.clone());
        }
    }

    let log_tx = tx.clone();
    let logf: Option<LogFn> = Some(Arc::new(move |level: &str, msg: String| {
        let _ = log_tx.send(Event::Log(level.to_string(), msg));
    }));
    let manager = match Manager::new_manager(
        ExecOptions {
            dir: dir.clone(),
            connections,
            retry: 3,
            retry_wait: Duration::from_secs(2),
            continue_: true,
            chunk_size,
            timeout: Duration::from_secs(30),
            user_agent: user_agent.clone(),
            check_cert: true,
            max_redirect: 10,
            profile: "odm".into(),
            disable_timeout: disable_timeout != 0,
            ..Default::default()
        },
        logf,
    ) {
        Ok(manager) => Arc::new(manager),
        Err(_) => return -1,
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return -1,
    };

    let cancel_ctx = Ctx::new();
    let join = rt.spawn(orchestrate(
        work,
        manager,
        connections,
        chunk_size,
        slots,
        disable_timeout != 0,
        cancel_ctx.clone(),
        tx,
        dir.clone(),
        user_agent.clone(),
    ));
    let cancelled = AtomicBool::new(false);
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Done) => break,
            Ok(event) => dispatch_event(event, progress_cb, log_cb, complete_cb, ctx),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if !cancelled.load(Ordering::Relaxed)
            && cancel_cb
                .map(|callback| callback(ctx) != 0)
                .unwrap_or(false)
        {
            cancelled.store(true, Ordering::Relaxed);
            cancel_ctx.cancel();
        }
    }

    let batch = match rt.block_on(join) {
        Ok(batch) => batch,
        Err(_) => {
            let count = results.len();
            BatchResult {
                outcomes: (0..count)
                    .map(|_| Outcome::failed("ODM worker failed"))
                    .collect(),
                optional: files.iter().map(|file| file.optional != 0).collect(),
            }
        }
    };
    for (result, outcome) in results.iter_mut().zip(batch.outcomes.iter()) {
        *result = outcome.status;
    }
    batch.return_code()
}

/// # Safety
/// `files` must point to `nfiles` valid entries, `results` to `nfiles` ints,
/// every string pointer must be NUL-terminated and stay alive for the call,
/// and `ctx` must outlive the call. Panics are caught and reported as -1.
#[no_mangle]
pub unsafe extern "C" fn odm_pacman_download(
    files: *const OdmPacmanFile,
    nfiles: c_int,
    dir: *const c_char,
    connections: c_int,
    chunk_size: c_longlong,
    slots: c_int,
    user_agent: *const c_char,
    progress_cb: Option<ProgressFn>,
    log_cb: Option<LogFnC>,
    complete_cb: Option<CompleteFn>,
    cancel_cb: Option<CancelFn>,
    disable_timeout: c_int,
    ctx: *mut c_void,
    results: *mut c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller upholds the C ABI contract above.
        unsafe {
            run(
                files,
                nfiles,
                dir,
                connections,
                chunk_size,
                slots,
                user_agent,
                progress_cb,
                log_cb,
                complete_cb,
                cancel_cb,
                disable_timeout,
                ctx,
                results,
            )
        }
    }))
    .unwrap_or(-1)
}
