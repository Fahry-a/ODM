use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::raw::{c_char, c_int, c_longlong, c_void};
use std::thread::ThreadId;

use pacman_ffi::{odm_pacman_download, OdmPacmanFile, ODM_PACMAN_DOWNLOADED};

fn headers(stream: &mut TcpStream) -> String {
    let mut input = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        input.extend_from_slice(&buf[..n]);
        if input.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&input).into_owned()
}

fn spawn_server(not_found: bool, body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/db", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let request = headers(&mut stream);
                let head = request.starts_with("HEAD ");
                if not_found {
                    let response = b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 1\r\n\r\nx";
                    let _ = stream.write_all(response);
                    return;
                }
                if head {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    return;
                }
                let range = request
                    .split("\r\n")
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("range") {
                            value.trim().strip_prefix("bytes=")
                        } else {
                            None
                        }
                    })
                    .and_then(|value| value.split_once('-'))
                    .map(|(start, end)| {
                        let start = start.parse::<usize>().unwrap_or(0);
                        let end = end.parse::<usize>().unwrap_or(body.len() - 1);
                        (start, end.min(body.len() - 1))
                    });
                if let Some((start, end)) = range {
                    let response = format!(
                        "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\n\r\n",
                        body.len(),
                        end - start + 1
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(&body[start..=end]);
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(body);
                }
            });
        }
    });
    url
}

#[derive(Default)]
struct CallbackState {
    threads: Vec<ThreadId>,
    effective_url: String,
}

extern "C" fn progress(
    _index: c_int,
    _url: *const c_char,
    _state: c_int,
    _done: c_longlong,
    _total: c_longlong,
    _connections: c_int,
    ctx: *mut c_void,
) {
    // SAFETY: ctx points to CallbackState for the duration of the FFI call.
    let state = unsafe { &mut *(ctx as *mut CallbackState) };
    state.threads.push(std::thread::current().id());
}

extern "C" fn complete(
    _index: c_int,
    _status: c_int,
    _done: c_longlong,
    _total: c_longlong,
    _http_status: c_int,
    _mtime: c_longlong,
    _source_url: *const c_char,
    effective_url: *const c_char,
    _error: *const c_char,
    ctx: *mut c_void,
) {
    // SAFETY: ctx and effective_url remain valid for this synchronous callback.
    let state = unsafe { &mut *(ctx as *mut CallbackState) };
    state.threads.push(std::thread::current().id());
    if !effective_url.is_null() {
        state.effective_url = unsafe { std::ffi::CStr::from_ptr(effective_url) }
            .to_string_lossy()
            .into_owned();
    }
}

#[test]
fn failed_primary_uses_next_server_and_callbacks_stay_on_caller_thread() {
    let bad = spawn_server(true, b"");
    let good = spawn_server(false, b"database");
    let primary = CString::new(bad).unwrap();
    let mirror = CString::new(good.clone()).unwrap();
    let filename = CString::new("db.part").unwrap();
    let dir_path = std::env::temp_dir().join(format!("odm-ffi-failover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = CString::new(dir_path.to_string_lossy().as_bytes()).unwrap();
    let mirrors = [mirror.as_ptr()];
    let file = OdmPacmanFile {
        url: primary.as_ptr(),
        filename: filename.as_ptr(),
        mirrors: mirrors.as_ptr(),
        mirror_count: 1,
        expected_size: 8,
        max_size: 128,
        if_modified_since: 0,
        allow_resume: 0,
        optional: 0,
    };
    let mut result = 0;
    let mut callbacks = CallbackState::default();
    let caller = std::thread::current().id();

    let ret = unsafe {
        odm_pacman_download(
            &file,
            1,
            dir.as_ptr(),
            2,
            4,
            1,
            std::ptr::null(),
            Some(progress),
            None,
            Some(complete),
            None,
            0,
            &mut callbacks as *mut CallbackState as *mut c_void,
            &mut result,
        )
    };

    assert_eq!(ret, 0);
    assert_eq!(result, ODM_PACMAN_DOWNLOADED);
    assert_eq!(
        std::fs::read(dir_path.join("db.part")).unwrap(),
        b"database"
    );
    assert_eq!(callbacks.effective_url, good);
    assert!(!callbacks.threads.is_empty());
    assert!(callbacks.threads.iter().all(|thread| *thread == caller));
}

fn spawn_ranged_server(
    fail_from: Option<usize>,
    body: &'static [u8],
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/db", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let seen = seen.clone();
            std::thread::spawn(move || {
                let request = headers(&mut stream);
                seen.lock().unwrap().push(request.clone());
                if request.starts_with("HEAD ") {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    return;
                }
                let range = request
                    .split("\r\n")
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("range") {
                            value.trim().strip_prefix("bytes=")
                        } else {
                            None
                        }
                    })
                    .and_then(|value| value.split_once('-'))
                    .map(|(start, end)| {
                        let start = start.parse::<usize>().unwrap_or(0);
                        let end = end.parse::<usize>().unwrap_or(body.len() - 1);
                        (start, end.min(body.len() - 1))
                    });
                let Some((start, end)) = range else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(body);
                    return;
                };
                if fail_from.is_some_and(|from| start >= from) {
                    let response = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\nConnection: close\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    return;
                }
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\n\r\n",
                    body.len(),
                    end - start + 1
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body[start..=end]);
            });
        }
    });
    (url, requests)
}

#[test]
fn resume_completes_partial_output_without_redownloading_finished_chunks() {
    let body: &'static [u8] = b"0123456789abcdef0123456789abcdef";
    let (broken, _) = spawn_ranged_server(Some(8), body);
    let dir_path = std::env::temp_dir().join(format!("odm-ffi-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = CString::new(dir_path.to_string_lossy().as_bytes()).unwrap();
    let filename = CString::new("db.part").unwrap();

    let download = |url: &str, allow_resume: c_int| {
        let url = CString::new(url).unwrap();
        let file = OdmPacmanFile {
            url: url.as_ptr(),
            filename: filename.as_ptr(),
            mirrors: std::ptr::null(),
            mirror_count: 0,
            expected_size: body.len() as c_longlong,
            max_size: 128,
            if_modified_since: 0,
            allow_resume,
            optional: 0,
        };
        let mut result = 0;
        let ret = unsafe {
            odm_pacman_download(
                &file,
                1,
                dir.as_ptr(),
                2,
                4,
                1,
                std::ptr::null(),
                None,
                None,
                None,
                None,
                0,
                std::ptr::null_mut(),
                &mut result,
            )
        };
        (ret, result)
    };

    let (ret, result) = download(&broken, 1);
    assert_eq!(ret, -1);
    assert_eq!(result, pacman_ffi::ODM_PACMAN_FAILED);
    assert_eq!(
        std::fs::metadata(dir_path.join("db.part")).unwrap().len(),
        8
    );
    assert!(dir_path.join("db.part.odm").is_file());

    let (good, requests) = spawn_ranged_server(None, body);
    let (ret, result) = download(&good, 1);
    assert_eq!(ret, 0);
    assert_eq!(result, ODM_PACMAN_DOWNLOADED);
    assert_eq!(std::fs::read(dir_path.join("db.part")).unwrap(), body);
    assert!(!dir_path.join("db.part.odm").exists());
    let requests = requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("Range: bytes=0-3")),
        "finished chunks were downloaded again: {requests:?}"
    );
    let _ = std::fs::remove_dir_all(&dir_path);
}
