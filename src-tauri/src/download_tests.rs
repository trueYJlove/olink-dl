//! 本地回环夹具，不使用真实网盘、外网、证书或生产文件。
use crate::{
    engine::{validate_options, Control, Engine},
    net::HttpClient,
    output::Output,
    source::{safe_filename, Source},
};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    url: String,
    path: String,
    server: thread::JoinHandle<Vec<String>>,
}

fn response(head: &str, body: &str) -> String {
    format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n{body}")
}

fn segment(tag: &str, range: &str, body: &str) -> String {
    response(&format!("206 Partial Content\r\nETag: \"{tag}\"\r\nContent-Range: bytes {range}\r\nContent-Length: {}",body.len()),body)
}

fn probe() -> String {
    segment("v1", "0-0/4", "a")
}
fn full() -> String {
    segment("v1", "0-3/4", "abcd")
}

impl Fixture {
    fn new(replies: Vec<String>) -> Self {
        let path = test_path();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let start = Instant::now();
                let mut socket = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && start.elapsed() < Duration::from_secs(8) =>
                        {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(e) => panic!("回环连接失败：{e}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    let mut b = [0];
                    socket.read_exact(&mut b).unwrap();
                    req.push(b[0]);
                }
                let req = String::from_utf8(req).unwrap();
                assert!(req.contains(&format!("Host: {addr}\r\n")));
                if reply == "@multi" {
                    let response = if req.contains("\r\nRange: bytes=0-1048575\r\n") {
                        segment("v1", "0-1048575/1048579", &"a".repeat(1_048_576))
                    } else {
                        assert!(req.contains("\r\nRange: bytes=1048576-1048578\r\n"));
                        segment("v1", "1048576-1048578/1048579", "xyz")
                    };
                    socket.write_all(response.as_bytes()).unwrap();
                } else {
                    socket.write_all(reply.as_bytes()).unwrap();
                }
                requests.push(req);
            }
            requests
        });
        Self {
            server,
            url: format!("http://{addr}/d/file?key=do-not-persist#fragment"),
            path,
        }
    }
    fn job(&self, verify: bool) -> Engine {
        Engine {
            src: Source::new(&self.url, HttpClient::new(false, 5)).unwrap(),
            out_path: self.path.clone(),
            conns: 1,
            chunk: 0,
            verify,
            control: Arc::new(Control::default()),
        }
    }
    fn end(self) -> Vec<String> {
        let requests = self.server.join().unwrap();
        fs::remove_dir_all(std::path::Path::new(&self.path).parent().unwrap()).unwrap();
        requests
    }
    fn partial(&self) -> String {
        format!("{}.olinkpart", self.path)
    }
    fn state(&self) -> String {
        format!("{}.olinkstate", self.path)
    }
}

#[test]
fn no_clobber_before_or_during_download() {
    let f = Fixture::new(vec![probe()]);
    fs::write(&f.path, b"keep old").unwrap();
    let done = f.job(false).run(|_| {});
    assert!(!done.ok);
    assert_eq!(fs::read(&f.path).unwrap(), b"keep old");
    f.end();

    let f = Fixture::new(vec![probe(), full()]);
    let done = f.job(false).run(|p| {
        if p.state == "finishing" {
            fs::write(&f.path, b"new file").unwrap();
        }
    });
    assert!(!done.ok);
    assert_eq!(fs::read(&f.path).unwrap(), b"new file");
    assert_eq!(fs::read(f.partial()).unwrap(), b"abcd");
    f.end();
}

#[test]
fn legacy_state_is_never_assumed_to_belong_to_a_task() {
    let f = Fixture::new(vec![probe()]);
    fs::write(&f.path, b"old!").unwrap();
    fs::write(f.state(), br#"{"size":4,"done":[[0,3]]}"#).unwrap();
    assert!(!f.job(false).run(|_| {}).ok);
    assert_eq!(fs::read(&f.path).unwrap(), b"old!");
    assert!(fs::metadata(f.state()).is_ok());
    f.end();
}

#[test]
fn successful_sample_and_no_false_claim_when_disabled() {
    for verify in [false, true] {
        let mut replies = vec![probe(), full()];
        if verify {
            replies.push(full());
        }
        let f = Fixture::new(replies);
        let done = f.job(verify).run(|_| {});
        assert!(done.ok, "{}", done.message);
        assert_eq!(done.message.contains("校验通过"), verify);
        assert_eq!(fs::read(&f.path).unwrap(), b"abcd");
        assert!(!std::path::Path::new(&f.state()).exists());
        assert!(!std::path::Path::new(&f.partial()).exists());
        let req = f.end();
        assert!(req[1].contains("If-Match: \"v1\""));
        assert!(!req[0].contains("#fragment"));
    }
}

#[test]
fn no_range_or_weak_tag_uses_exact_single_stream() {
    for probe in [
        response("200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: 4","abcd"),
        response("206 Partial Content\r\nContent-Length: 1\r\nETag: W/\"v1\"\r\nContent-Range: bytes 0-0/4","a"),
    ]{
        let f=Fixture::new(vec![probe,response("200 OK\r\nContent-Length: 4","abcd")]);
        let job=f.job(true);
        assert!(!job.src.info.ranged);
        let done=job.run(|_|{});
        assert!(done.ok);
        assert!(!done.message.contains("校验通过"));
        assert_eq!(fs::read(&f.path).unwrap(),b"abcd");
        assert!(!f.end()[1].contains("\r\nRange:"));
    }
}

#[test]
fn inconsistent_partial_response_never_publishes() {
    for bad in [
        segment("v1","0-3/5","abcd"),
        segment("v1","1-3/4","bcd"),
        segment("v2","0-3/4","wxyz"),
        response("200 OK\r\nContent-Length: 4\r\nETag: \"v1\"","abcd"),
        response("206 Partial Content\r\nContent-Length: 4\r\nETag: \"v1\"\r\nContent-Range: bytes 0-3/4","ab"),
        response("206 Partial Content\r\nContent-Length: 4\r\nETag: \"v1\"\r\nContent-Range: bytes 0-3/4\r\nTransfer-Encoding: chunked",""),
    ]{
        let f=Fixture::new(vec![probe(),bad]);
        let done=f.job(false).run(|_|{});
        assert!(!done.ok && !done.cancelled);
        assert!(!std::path::Path::new(&f.path).exists());
        f.end();
    }
}

#[test]
fn failed_sample_is_not_success_and_restart_checks_the_file() {
    let f = Fixture::new(vec![
        probe(),
        full(),
        response("503 Unavailable\r\nContent-Length: 0", ""),
        probe(),
        probe(),
    ]);
    let first = f.job(true).run(|_| {});
    assert!(!first.ok && first.message.contains("校验"));
    assert!(!std::path::Path::new(&f.path).exists());
    assert!(!fs::read_to_string(f.state())
        .unwrap()
        .contains("do-not-persist"));
    fs::write(f.partial(), b"edit").unwrap();
    let edited = f.job(false).run(|_| {});
    assert!(!edited.ok && edited.message.contains("内容已变化"));
    fs::write(f.partial(), b"abcd").unwrap();
    assert!(f.job(false).run(|_| {}).ok);
    assert_eq!(fs::read(&f.path).unwrap(), b"abcd");
    f.end();
}

#[test]
fn changed_validator_restarts_even_for_equal_length() {
    let f = Fixture::new(vec![
        probe(),
        full(),
        segment("v2", "0-0/4", "w"),
        segment("v2", "0-3/4", "wxyz"),
    ]);
    let first = f.job(true);
    let control = first.control.clone();
    let result = first.run(|p| {
        if p.state.starts_with("verifying") {
            assert!(control.cancel());
        }
    });
    assert!(result.cancelled && !result.ok);
    assert!(!std::path::Path::new(&f.path).exists());
    let retry = f.job(false);
    let control = retry.control.clone();
    let result = retry.run(|_| {});
    assert!(result.ok && !control.cancel());
    assert_eq!(fs::read(&f.path).unwrap(), b"wxyz");
    f.end();
}

#[test]
fn mismatched_sample_invalidates_checkpoint() {
    let f = Fixture::new(vec![
        probe(),
        full(),
        segment("v1", "0-3/4", "xxxx"),
        probe(),
        full(),
    ]);
    let result = f.job(true).run(|_| {});
    assert!(!result.ok && result.message.contains("校验失败"));
    assert!(f.job(false).run(|_| {}).ok);
    assert_eq!(fs::read(&f.path).unwrap(), b"abcd");
    f.end();
}

#[test]
fn concurrent_open_and_invalid_intervals_fail_closed() {
    let f = Fixture::new(vec![probe()]);
    let src = f.job(false).src;
    let first = Output::open(&f.path, &src, || Ok(())).unwrap();
    assert!(Output::open(&f.path, &src, || Ok(())).is_err());
    drop(first);
    let mut saved: serde_json::Value =
        serde_json::from_slice(&fs::read(f.state()).unwrap()).unwrap();
    for (start, end) in [(3, 2), (0, 4), (1, u64::MAX)] {
        saved["blocks"] = serde_json::json!([{"start":start,"end":end,"sha256":""}]);
        fs::write(f.state(), saved.to_string()).unwrap();
        assert!(Output::open(&f.path, &src, || Ok(())).is_err());
    }
    f.end();
}

#[test]
fn redirects_keep_custom_port_and_strip_fragment() {
    let f = Fixture::new(vec![
        response(
            "302 Found\r\nLocation: ../other?query=1#anchor\r\nContent-Length: 0",
            "",
        ),
        probe(),
    ]);
    let _ = f.job(false);
    assert!(f.end()[1].starts_with("GET /other?query=1 HTTP/1.1\r\n"));
}

#[test]
fn filename_and_option_guards() {
    assert_eq!(safe_filename("CON.txt"), "_CON.txt");
    assert_eq!(safe_filename("..."), "download.bin");
    assert_eq!(safe_filename("中文.iso"), "中文.iso");
    for (conns, chunk) in [(0, 0), (65, 0), (1, u64::MAX), (64, 1)] {
        assert!(validate_options(conns, chunk).is_err());
    }
    assert!(validate_options(64, 16 * 1024 * 1024).is_ok());
}

#[test]
fn multiple_workers_publish_the_exact_body_in_offset_order() {
    let f = Fixture::new(vec![
        segment("v1", "0-0/1048579", "a"),
        "@multi".into(),
        "@multi".into(),
    ]);
    let mut job = f.job(false);
    job.conns = 2;
    let done = job.run(|_| {});
    assert!(done.ok, "{}", done.message);
    let bytes = fs::read(&f.path).unwrap();
    assert!(bytes[..1_048_576].iter().all(|&b| b == b'a'));
    assert_eq!(&bytes[1_048_576..], b"xyz");
    f.end();
}

#[test]
fn one_completed_block_is_not_downloaded_again_after_interruption() {
    let first = segment("v1", "0-0/1048579", "a");
    let f = Fixture::new(vec![
        first.clone(),
        "@multi".into(),
        response("503 Unavailable\\r\\nContent-Length: 0", ""),
        first,
        "@multi".into(),
    ]);
    let result = f.job(false).run(|_| {});
    assert!(!result.ok && !std::path::Path::new(&f.path).exists());
    let result = f.job(false).run(|_| {});
    assert!(result.ok, "{}", result.message);
    assert_eq!(&fs::read(&f.path).unwrap()[1_048_576..], b"xyz");
    assert!(f.end()[4].contains("Range: bytes=1048576-1048578"));
}

#[test]
fn oversized_plan_fails_before_file_creation() {
    let f = Fixture::new(vec![segment("v1", "0-0/9999999999999999", "a")]);
    let result = f.job(false).run(|_| {});
    assert!(!result.ok && !std::path::Path::new(&f.partial()).exists());
    f.end();
}

#[test]
fn retry_count_includes_recovered_and_exhausted_requests() {
    for recovered in [false, true] {
        let replies = if recovered {
            vec![probe(), String::new(), full()]
        } else {
            vec![probe(), String::new(), String::new(), String::new()]
        };
        let f = Fixture::new(replies);
        let mut errors = 0;
        let result = f.job(false).run(|p| errors = p.errors);
        assert_eq!(result.ok, recovered);
        assert_eq!(errors, if recovered { 1 } else { 2 });
        f.end();
    }
}

fn test_path() -> String {
    let dir = std::env::temp_dir().join(format!(
        "olink-test-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    dir.join("test.bin").to_str().unwrap().to_owned()
}

fn read_request(listener: &TcpListener) -> (std::net::TcpStream, String) {
    let (mut socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut req = Vec::new();
    while !req.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        socket.read_exact(&mut b).unwrap();
        req.push(b[0]);
    }
    (socket, String::from_utf8(req).unwrap())
}

// 不再发送任何响应字节，要求客户端主动关闭，而非等待读超时或下一块。
fn assert_peer_closed(mut socket: std::net::TcpStream) {
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("取消后连接仍存活或收到新请求：{other:?}"),
    }
}

#[test]
fn cancelling_stalled_download_closes_every_connection_and_releases_output() {
    use std::sync::mpsc;
    for ranged in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/d/stalled", listener.local_addr().unwrap());
        let (ready, rx) = mpsc::channel();
        let producer = thread::spawn(move || {
            let (mut probe, _) = read_request(&listener);
            let header = if ranged {
                "206 Partial Content\r\nContent-Range: bytes 0-0/2097152\r\nContent-Length: 1"
            } else {
                "200 OK\r\nContent-Length: 2097152"
            };
            write!(
                probe,
                "HTTP/1.1 {header}\r\nETag: \"test\"\r\nConnection: close\r\n\r\nx"
            )
            .unwrap();
            drop(probe);
            let mut streams = Vec::new();
            for _ in 0..if ranged { 2 } else { 1 } {
                let (mut socket, request) = read_request(&listener);
                let header = if ranged {
                    let range = request
                        .split("Range: bytes=")
                        .nth(1)
                        .unwrap()
                        .split("\r\n")
                        .next()
                        .unwrap();
                    format!("206 Partial Content\r\nContent-Range: bytes {range}/2097152\r\nContent-Length: 1048576")
                } else {
                    "200 OK\r\nContent-Length: 2097152".to_string()
                };
                write!(socket, "HTTP/1.1 {header}\r\nETag: \"test\"\r\n\r\n").unwrap();
                socket.write_all(&[b'x'; 4096]).unwrap();
                streams.push(socket);
            }
            ready.send(()).unwrap();
            for socket in streams {
                assert_peer_closed(socket);
            }
        });
        let path = test_path();
        let control = Arc::new(Control::default());
        let job = Engine {
            src: Source::new(&url, HttpClient::new(false, 25)).unwrap(),
            out_path: path.clone(),
            conns: 2,
            chunk: 1024 * 1024,
            verify: true,
            control: control.clone(),
        };
        let (tx, done) = mpsc::channel();
        let worker = thread::spawn(move || tx.send(job.run(|_| {})).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(control.cancel());
        let result = done
            .recv_timeout(Duration::from_secs(2))
            .expect("取消未唤醒阻塞读取");
        assert!(result.cancelled && !result.ok);
        producer.join().unwrap();
        worker.join().unwrap();
        assert!(!std::path::Path::new(&path).exists());
        let part = format!("{path}.olinkpart");
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(part)
            .unwrap();
        file.try_lock().expect("取消完成后仍有写线程持锁");
        drop(file);
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(format!("{path}.olinkstate")).unwrap()).unwrap();
        assert!(state["blocks"].as_array().unwrap().is_empty());
        fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
    }
}

#[test]
fn cancellation_interrupts_waiting_for_probe_headers() {
    use std::sync::mpsc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/d/probe", listener.local_addr().unwrap());
    let control = Control::default();
    let mut client = HttpClient::new(false, 25);
    client.interrupt = control.interrupt.clone();
    let (tx, done) = mpsc::channel();
    let worker = thread::spawn(move || tx.send(Source::new(&url, client).is_err()).unwrap());
    let (socket, _) = read_request(&listener);
    assert!(control.cancel());
    assert!(done.recv_timeout(Duration::from_secs(2)).unwrap());
    assert_peer_closed(socket);
    worker.join().unwrap();
}

#[test]
fn fragmented_headers_preserve_buffered_bytes_and_wait_for_the_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = url::Url::parse(&format!("http://{}/slow", listener.local_addr().unwrap())).unwrap();
    let server = thread::spawn(move || {
        let (mut peer, _) = read_request(&listener);
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Le").unwrap();
        thread::sleep(Duration::from_millis(40));
        peer.write_all(b"ngth: 4\r\n\r").unwrap();
        thread::sleep(Duration::from_millis(40));
        peer.write_all(b"\nab").unwrap();
        // 正常正文间隔跨越多个 100ms 轮询周期，不能被当成传输超时。
        thread::sleep(Duration::from_millis(450));
        peer.write_all(b"cd").unwrap();
    });
    let client = HttpClient::new(false, 25);
    let mut response = client
        .request(client.connect(&url).unwrap(), &url, &[])
        .unwrap();
    assert_eq!(response.header("content-length"), Some("4"));
    let mut bytes = [0; 4];
    let buffered = response.buffered.len();
    bytes[..buffered].copy_from_slice(&response.buffered);
    response.stream.read_exact(&mut bytes[buffered..]).unwrap();
    assert_eq!(&bytes, b"abcd");
    server.join().unwrap();
}

fn chunked(body: &str) -> String {
    response("200 OK\r\nTransfer-Encoding: Chunked", body)
}

#[test]
fn chunked_stream_publishes_decoded_bytes_and_restarts_instead_of_resuming() {
    let complete = chunked("1;part=1\r\nx\r\n2\r\nyz\r\n0\r\nX-Note: done\r\n\r\n");
    let f = Fixture::new(vec![
        complete.clone(),
        chunked("5\r\nfirst\r\n"),
        complete.clone(),
        complete,
    ]);
    let first = f.job(true);
    assert!(!first.src.info.ranged && first.src.info.size.is_none());
    assert_eq!(first.src.info.direct_host, "127.0.0.1");
    assert!(!first.run(|_| {}).ok);
    assert!(!std::path::Path::new(&f.path).exists());
    assert_eq!(fs::read(f.partial()).unwrap(), b"first");
    let mut last = None;
    let done = f.job(true).run(|p| last = Some((p.total, p.downloaded)));
    assert!(done.ok, "{}", done.message);
    assert_eq!(last, Some((Some(3), 3)));
    assert!(!done.message.contains("校验通过") && !done.message.contains("已核对长度"));
    assert_eq!(fs::read(&f.path).unwrap(), b"xyz");
    let requests = f.end();
    for i in [1, 3] {
        assert!(!requests[i].contains("\r\nRange:"));
    }
}

#[test]
fn chunked_range_and_verification_still_require_exact_decoded_length() {
    let header = "206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 0-3/4\r\nTransfer-Encoding: chunked";
    let data = response(header, "4\r\nabcd\r\n0\r\n\r\n");
    let response_header = "206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 0-0/4\r\nTransfer-Encoding: chunked";
    let invalid = Fixture::new(vec![response(response_header, "2\r\nab\r\n0\r\n\r\n")]);
    assert!(Source::new(&invalid.url, HttpClient::new(false, 5)).is_err());
    invalid.end();
    let f = Fixture::new(vec![
        response(response_header, "1\r\na\r\n0\r\n\r\n"),
        data.clone(),
        data,
    ]);
    let done = f.job(true).run(|_| {});
    assert!(
        done.ok && done.message.contains("校验通过"),
        "{}",
        done.message
    );
    assert_eq!(fs::read(&f.path).unwrap(), b"abcd");
    f.end();
    for encoded in [
        "3\r\nabc\r\n0\r\n\r\n",
        "5\r\nabcde\r\n0\r\n\r\n",
        "4\r\nabcd\r\n0\r\n",
    ] {
        let f = Fixture::new(vec![probe(), response(header, encoded)]);
        assert!(!f.job(false).run(|_| {}).ok);
        assert!(!std::path::Path::new(&f.path).exists());
        f.end();
    }
}

#[test]
fn chunked_requires_complete_framing_and_rejects_unsupported_codings() {
    let body = "1\r\na\r\n0\r\n\r\n";
    for reply in [
        chunked("0\r\n\r\n"),
        chunked("4\r\nab"),
        chunked("1\r\na\r\n0\r\nX-Note: incomplete\r\n"),
        response(
            "200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked",
            body,
        ),
        response(
            "200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked",
            body,
        ),
        response("200 OK\r\nTransfer-Encoding: gzip, chunked", body),
    ] {
        let f = Fixture::new(vec![chunked(body), reply]);
        let result = f.job(false).run(|_| {});
        assert!(!result.ok && !result.cancelled);
        assert!(!std::path::Path::new(&f.path).exists());
        f.end();
    }
}

#[test]
fn chunked_finishes_at_terminator_without_waiting_for_connection_close() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/d/public.txt", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut p, _) = read_request(&listener);
        p.write_all(chunked("1\r\na\r\n0\r\n\r\n").as_bytes())
            .unwrap();
        drop(p);
        let (mut s, _) = read_request(&listener);
        s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n")
            .unwrap();
        s.write_all(b"1\r\nb\r\n0\r\n\r\n").unwrap();
        assert_peer_closed(s);
    });
    let path = test_path();
    let job = Engine {
        src: Source::new(&url, HttpClient::new(false, 5)).unwrap(),
        out_path: path.clone(),
        conns: 2,
        chunk: 0,
        verify: true,
        control: Arc::default(),
    };
    let mut unknown = false;
    let done = job.run(|p| {
        if p.state == "downloading" {
            assert!(p.total.is_none() && p.eta == 0.0);
            unknown = true;
        }
    });
    server.join().unwrap();
    assert!(done.ok && unknown, "{}", done.message);
    assert_eq!(fs::read(&path).unwrap(), b"ab");
    fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
}

#[test]
fn chunked_cancellation_while_waiting_for_terminator_does_not_publish() {
    use std::sync::mpsc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/d/cancel", listener.local_addr().unwrap());
    let (ready, rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut p, _) = read_request(&listener);
        p.write_all(chunked("1\r\nx\r\n0\r\n\r\n").as_bytes())
            .unwrap();
        drop(p);
        let (mut s, _) = read_request(&listener);
        s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
            .unwrap();
        ready.send(()).unwrap();
        assert_peer_closed(s);
    });
    let path = test_path();
    let control = Arc::new(Control::default());
    let job = Engine {
        src: Source::new(&url, HttpClient::new(false, 25)).unwrap(),
        out_path: path.clone(),
        conns: 1,
        chunk: 0,
        verify: false,
        control: control.clone(),
    };
    let (tx, done) = mpsc::channel();
    let worker = thread::spawn(move || tx.send(job.run(|_| {})).unwrap());
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(control.cancel());
    let outcome = done.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(outcome.cancelled && !outcome.ok);
    worker.join().unwrap();
    server.join().unwrap();
    assert!(!std::path::Path::new(&path).exists());
    fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
}
