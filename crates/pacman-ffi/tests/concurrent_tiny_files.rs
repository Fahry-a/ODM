use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use pacman_ffi::{odm_pacman_download, OdmPacmanFile, ODM_PACMAN_DOWNLOADED};

static LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

extern "C" fn complete_cb(
    index: std::os::raw::c_int,
    status: std::os::raw::c_int,
    done: std::os::raw::c_longlong,
    total: std::os::raw::c_longlong,
    _http: std::os::raw::c_int,
    _mtime: std::os::raw::c_longlong,
    _src: *const std::os::raw::c_char,
    _eff: *const std::os::raw::c_char,
    error: *const std::os::raw::c_char,
    _ctx: *mut std::os::raw::c_void,
) {
    let error = if error.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    LOGS.lock().unwrap().push(format!(
        "done index={index} status={status} {done}/{total} error={error}"
    ));
}

extern "C" fn log_cb(
    level: *const std::os::raw::c_char,
    msg: *const std::os::raw::c_char,
    _ctx: *mut std::os::raw::c_void,
) {
    let level = unsafe { std::ffi::CStr::from_ptr(level) }.to_string_lossy();
    let msg = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy();
    LOGS.lock().unwrap().push(format!("[{level}] {msg}"));
}

fn read_headers(stream: &mut TcpStream) -> String {
    let mut input = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                input.extend_from_slice(&buf[..n]);
                if input.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&input).into_owned()
}

fn serve(listener: TcpListener, bodies: &'static Vec<(&'static str, &'static [u8])>) -> String {
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let request = read_headers(&mut stream);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let Some(body) = bodies.iter().find(|(p, _)| *p == path).map(|(_, b)| *b) else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    );
                    return;
                };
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

// Regression: rebalance-spawned workers must keep `Task::start` open until
// they finish; otherwise a start with an empty local queue reports a
// half-downloaded file as complete.
#[test]
fn many_tiny_files_complete() {
    let bodies: &'static Vec<(&'static str, &'static [u8])> = Box::leak(Box::new(vec![
        ("/a", &b"a"[..]),
        ("/cd", &b"cd"[..]),
        ("/redir", &b"redir-dest"[..]),
        ("/cdn", &b"cdn-alt"[..]),
        ("/cd-redir", &b"cd-redir-dest"[..]),
        ("/cdn2", &b"cdn-alt2"[..]),
    ]));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = serve(listener, bodies);

    for iteration in 0..100 {
        let dir_path =
            std::env::temp_dir().join(format!("odm-ffi-tiny-{}-{iteration}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).unwrap();
        let dir = CString::new(dir_path.to_string_lossy().as_bytes()).unwrap();

        let names: Vec<CString> = (0..bodies.len())
            .map(|index| CString::new(format!("out{index}.part")).unwrap())
            .collect();
        let urls: Vec<CString> = bodies
            .iter()
            .map(|(path, _)| {
                CString::new(format!("{base}{}", path.trim_start_matches('/'))).unwrap()
            })
            .collect();
        let files: Vec<OdmPacmanFile> = names
            .iter()
            .zip(urls.iter())
            .map(|(name, url)| OdmPacmanFile {
                url: url.as_ptr(),
                filename: name.as_ptr(),
                mirrors: std::ptr::null(),
                mirror_count: 0,
                expected_size: 0,
                max_size: 0,
                if_modified_since: 0,
                allow_resume: 0,
                optional: 0,
            })
            .collect();
        LOGS.lock().unwrap().clear();
        let mut results = vec![0; files.len()];
        let ret = unsafe {
            odm_pacman_download(
                files.as_ptr(),
                files.len() as i32,
                dir.as_ptr(),
                5,
                4 * 1024 * 1024,
                5,
                std::ptr::null(),
                None,
                Some(log_cb),
                Some(complete_cb),
                None,
                0,
                std::ptr::null_mut(),
                results.as_mut_ptr(),
            )
        };
        assert_eq!(
            ret,
            0,
            "iteration {iteration} return code, results {results:?}, logs {:?}",
            LOGS.lock().unwrap()
        );
        for (index, (path, body)) in bodies.iter().enumerate() {
            let out = dir_path.join(format!("out{index}.part"));
            let got = std::fs::read(&out).unwrap_or_default();
            assert_eq!(
                got,
                *body,
                "iteration {iteration}: {path} got {} bytes",
                got.len()
            );
        }
        assert!(
            results
                .iter()
                .all(|status| *status == ODM_PACMAN_DOWNLOADED),
            "iteration {iteration}: results {results:?}"
        );
        let _ = std::fs::remove_dir_all(&dir_path);
    }
}
