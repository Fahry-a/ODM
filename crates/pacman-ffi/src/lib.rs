//! C ABI shim so libalpm (pacman) can run ODM's downloader in-process.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_longlong, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use download::task::{Error, ProgressView, TaskState};
use download::{Ctx, ExecOptions, LogFn, Manager, Task, TaskOptions};
use scheduler::{compute, FileInput, ProgressCB, Scheduler, TaskMaker, DEFAULT_MAX_CONNECTIONS};
use transport::ProbeResult;

type ProgressFn =
    extern "C" fn(*const c_char, *const c_char, c_int, c_longlong, c_longlong, c_int, *mut c_void);
type LogFnC = extern "C" fn(*const c_char, *const c_char, *mut c_void);

#[repr(C)]
pub struct OdmPacmanFile {
    pub url: *const c_char,
    pub filename: *const c_char,
    pub mirrors: *const *const c_char,
    pub mirror_count: c_int,
}

/* Raw pointers are not Send/Sync; the C side guarantees ctx outlives the call. */
#[derive(Clone, Copy)]
struct CtxAddr(usize);
unsafe impl Send for CtxAddr {}
unsafe impl Sync for CtxAddr {}

fn to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

#[allow(clippy::too_many_arguments)] // the C ABI fixes this signature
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
    ctx: *mut c_void,
    results: *mut c_int,
) -> c_int {
    if files.is_null()
        || dir.is_null()
        || results.is_null()
        || nfiles <= 0
        || connections < 1
        || slots < 1
        || chunk_size <= 0
    {
        return if nfiles == 0 { 1 } else { -1 };
    }
    let files = std::slice::from_raw_parts(files, nfiles as usize);
    let results = std::slice::from_raw_parts_mut(results, nfiles as usize);
    let dir = to_string(dir);
    let user_agent = to_string(user_agent);
    let ctx_addr = CtxAddr(ctx as usize);

    let logf: Option<LogFn> = log_cb.map(|cb| {
        let ctx = ctx_addr;
        Arc::new(move |level: &str, msg: String| {
            if let (Ok(l), Ok(m)) = (CString::new(level), CString::new(msg)) {
                cb(l.as_ptr(), m.as_ptr(), ctx.0 as *mut c_void);
            }
        }) as LogFn
    });

    let opts = ExecOptions {
        dir: dir.clone(),
        connections,
        retry: 3,
        retry_wait: Duration::from_secs(2),
        continue_: true,
        chunk_size,
        timeout: Duration::from_secs(30),
        user_agent: user_agent.clone(),
        check_cert: true,
        max_redirect: 5,
        profile: "odm".into(),
        ..Default::default()
    };
    let mgr = match Manager::new_manager(opts, logf.clone()) {
        Ok(m) => Arc::new(m),
        Err(_) => return -1,
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(_) => return -1,
    };

    let mut tasks: HashMap<String, Arc<Task>> = HashMap::new();
    let mut inputs: Vec<FileInput> = Vec::with_capacity(files.len());
    let mut urls: Vec<String> = Vec::with_capacity(files.len());
    for (i, f) in files.iter().enumerate() {
        let url = to_string(f.url);
        let filename = to_string(f.filename);
        let mut mirrors = Vec::new();
        if !f.mirrors.is_null() && f.mirror_count > 0 {
            let m = std::slice::from_raw_parts(f.mirrors, f.mirror_count as usize);
            mirrors = m.iter().map(|p| to_string(*p)).collect();
        }
        if url.is_empty() || filename.is_empty() {
            results[i] = 0;
            continue;
        }
        let t = Task::new(
            format!("odm-{:03}", i + 1),
            &url,
            TaskOptions {
                output_name: filename,
                dir: dir.clone(),
                mirrors,
                retry: 3,
                retry_wait: Duration::from_secs(2),
                continue_: true,
                chunk_size,
                timeout: Duration::from_secs(30),
                user_agent: user_agent.clone(),
                profile: "odm".into(),
                ..Default::default()
            },
            mgr.client(),
            mgr.limiter(),
            logf.clone(),
        );
        inputs.push(FileInput {
            url: url.clone(),
            supports_range: true,
        });
        urls.push(url.clone());
        tasks.insert(url, t);
    }
    if inputs.is_empty() {
        return 1;
    }

    /* Same probe as the ODM CLI: a server without Range support gets one
     * connection and the pre-probe is reused inside Task::start. */
    let probes: Vec<(usize, Result<ProbeResult, String>)> = rt.block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for (i, url) in urls.iter().enumerate() {
            let client = mgr.client();
            let u = url.clone();
            set.spawn(async move { (i, client.probe(&u).await) });
        }
        let mut out = Vec::with_capacity(urls.len());
        while let Some(res) = set.join_next().await {
            if let Ok(v) = res {
                out.push(v);
            }
        }
        out
    });
    for (i, res) in probes {
        match res {
            Ok(pr) => {
                inputs[i].supports_range = pr.supports_range;
                if let Some(t) = tasks.get(&urls[i]) {
                    t.set_probe(Some(pr));
                }
            }
            Err(e) => {
                inputs[i].supports_range = false;
                if let Some(l) = logf.as_ref() {
                    l("warn", format!("probe failed for {}: {}", urls[i], e));
                }
            }
        }
    }

    let plan = match compute(connections, &inputs, slots, DEFAULT_MAX_CONNECTIONS) {
        Ok(p) => p,
        Err(_) => return -1,
    };
    let tasks = Arc::new(tasks);
    let maker: TaskMaker = {
        let tasks = tasks.clone();
        Arc::new(move |url: &str, _idx: i64| {
            tasks
                .get(url)
                .cloned()
                .map(|t| (t, 1))
                .ok_or_else(|| Error::msg("unknown url"))
        })
    };
    let prog: Option<ProgressCB> = progress_cb.map(|cb| {
        let ctx = ctx_addr;
        Arc::new(move |live: Vec<ProgressView>, queued: Vec<ProgressView>| {
            for v in live.iter().chain(queued.iter()) {
                let url = CString::new(v.url.as_str());
                let fname = CString::new(v.filename.as_str());
                if let (Ok(url), Ok(fname)) = (url, fname) {
                    cb(
                        url.as_ptr(),
                        fname.as_ptr(),
                        v.state as i32,
                        v.bytes_done,
                        v.total_size,
                        v.connections,
                        ctx.0 as *mut c_void,
                    );
                }
            }
        }) as ProgressCB
    });

    let sch = Scheduler::new_scheduler(plan, maker, prog);
    let (ok, failed) = rt.block_on(sch.run(&Ctx::new()));

    for (i, f) in files.iter().enumerate() {
        let url = to_string(f.url);
        if let Some(t) = tasks.get(&url) {
            results[i] = i32::from(t.state() == TaskState::Completed);
        }
    }

    if failed > 0 {
        -1
    } else if ok > 0 {
        0
    } else {
        1
    }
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
    ctx: *mut c_void,
    results: *mut c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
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
            ctx,
            results,
        )
    }))
    .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn empty_batch_is_a_noop() {
        let ret = unsafe {
            odm_pacman_download(
                ptr::null(),
                0,
                ptr::null(),
                1,
                4096,
                1,
                ptr::null(),
                None,
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(ret, 1);
    }

    #[test]
    fn failed_download_reports_result() {
        let url = CString::new("http://127.0.0.1:1/nope-1.0-1-x86_64.pkg.tar.zst").unwrap();
        let name = CString::new("nope-1.0-1-x86_64.pkg.tar.zst").unwrap();
        let dir = CString::new(std::env::temp_dir().to_string_lossy().as_bytes()).unwrap();
        let file = OdmPacmanFile {
            url: url.as_ptr(),
            filename: name.as_ptr(),
            mirrors: ptr::null(),
            mirror_count: 0,
        };
        let mut results = [1i32];
        let ret = unsafe {
            odm_pacman_download(
                &file,
                1,
                dir.as_ptr(),
                1,
                4096,
                1,
                ptr::null(),
                None,
                None,
                ptr::null_mut(),
                results.as_mut_ptr(),
            )
        };
        assert_eq!(ret, -1);
        assert_eq!(results[0], 0);
    }
}
