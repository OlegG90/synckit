//! Spike: does Apache OpenDAL fit as SyncKit's store layer?
//!
//! `opendal-probe cond60`             — 0.60's conditional WebDAV writes/deletes, redirects, refusals
//! `opendal-probe webdav-local`       — an in-process WebDAV server (dav-server) on 127.0.0.1
//! `opendal-probe webdav <url>`       — a real WebDAV server; SYNCKIT_DAV_USER / SYNCKIT_DAV_PASS
//! `opendal-probe fs <dir>`           — a folder, e.g. a UNC path to a NAS share
//!
//! Each run creates its own `synckit-spike-<millis>` folder and removes it at the end.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opendal::{ErrorKind, Operator, services};

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // With a provider-less transport feature OpenDAL installs no HTTP transport by itself.
    opendal_http_transport_reqwest::install_default();
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("webdav-local") => webdav_local().await,
        Some("webdav") if args.len() > 2 => webdav(&args[2]).await,
        Some("fs") if args.len() > 2 => fs(&args[2]).await,
        Some("cond60") => cond60().await,
        _ => {
            eprintln!("usage: opendal-probe webdav-local | webdav <url> | fs <dir>");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("FAILED: {e}");
        std::process::exit(1);
    }
}

fn run_id() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    format!("synckit-spike-{ms}")
}

// ---------------------------------------------------------------- WebDAV

async fn webdav_local() -> Result<(), String> {
    let dir = std::env::temp_dir().join(run_id());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let url = serve_dav(dir.clone()).await?;
    println!("local WebDAV server (dav-server) at {url}, files in {}", dir.display());
    let r = probe_webdav(&url, None).await;
    let _ = std::fs::remove_dir_all(&dir);
    r
}

async fn webdav(url: &str) -> Result<(), String> {
    let user = std::env::var("SYNCKIT_DAV_USER").ok();
    let pass = std::env::var("SYNCKIT_DAV_PASS").ok();
    let creds = user.zip(pass);
    probe_webdav(url, creds).await
}

async fn serve_dav(dir: std::path::PathBuf) -> Result<String, String> {
    use dav_server::{DavHandler, fakels::FakeLs, localfs::LocalFs};
    let dav = DavHandler::builder()
        .filesystem(LocalFs::new(dir, false, false, false))
        .locksystem(FakeLs::new())
        .build_handler();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let dav = dav.clone();
            tokio::spawn(async move {
                let io = hyper_util::rt::TokioIo::new(stream);
                let svc = hyper::service::service_fn(move |req| {
                    let dav = dav.clone();
                    async move { Ok::<_, std::convert::Infallible>(dav.handle(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    Ok(format!("http://{addr}"))
}

async fn probe_webdav(url: &str, creds: Option<(String, String)>) -> Result<(), String> {
    let root = format!("/{}/", run_id());
    let mut b = services::Webdav::default().endpoint(url).root(&root);
    if let Some((u, p)) = &creds {
        b = b.username(u).password(p);
    }
    let op = Operator::new(b).map_err(|e| e.to_string())?;
    print_caps(&op);

    let r = async {
        conditional_suite(&op).await?;
        // The same questions asked of the server directly, on a file that exists.
        op.write("raw.txt", "one").await.map_err(|e| format!("write: {e}"))?;
        let etag = op.stat("raw.txt").await.map_err(|e| format!("stat: {e}"))?.etag().map(str::to_owned);
        println!("-- right after the write (etag {})", etag.as_deref().unwrap_or("none"));
        raw_conditional(url, &root, creds.as_ref(), etag.as_deref());
        // Apache marks an ETag weak (W/"…") while the file is less than a second old, and If-Match
        // compares strongly, so a weak tag never matches. Ask again once the file has settled.
        op.write("raw.txt", "settled").await.map_err(|e| format!("write: {e}"))?;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let etag = op.stat("raw.txt").await.map_err(|e| format!("stat: {e}"))?.etag().map(str::to_owned);
        println!("-- 2.5 s after the write (etag {})", etag.as_deref().unwrap_or("none"));
        raw_conditional(url, &root, creds.as_ref(), etag.as_deref());
        Ok(())
    }
    .await;
    let _ = op.delete_with("/").recursive(true).await;
    r
}

/// What the server itself does with `If-Match` / `If-None-Match` on `PUT`, whatever OpenDAL sends.
fn raw_conditional(url: &str, root: &str, creds: Option<&(String, String)>, etag: Option<&str>) {
    let file = format!("{}{}raw.txt", url.trim_end_matches('/'), root);
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let auth = creds.map(|(u, p)| format!("Basic {}", b64(&format!("{u}:{p}"))));
    let put = |body: &str, header: Option<(&str, &str)>| {
        let mut r = agent.put(&file);
        if let Some(a) = &auth {
            r = r.header("Authorization", a);
        }
        if let Some((k, v)) = header {
            r = r.header(k, v);
        }
        r.send(body.as_bytes().to_vec()).map(|resp| resp.status().as_u16())
    };
    let say = |what: &str, r: Result<u16, ureq::Error>, want: u16| match r {
        Ok(s) => println!("raw {what}: {s} — {}", if s == want { "as RFC 7232 says" } else { "NOT enforced" }),
        Err(e) => println!("raw {what}: error {e}"),
    };
    say("PUT If-Match(stale) on an existing file", put("two", Some(("If-Match", "\"stale-etag\""))), 412);
    say("PUT If-None-Match(*) on an existing file", put("three", Some(("If-None-Match", "*"))), 412);
    match etag {
        Some(t) => {
            let ok = put("four", Some(("If-Match", t)));
            match ok {
                Ok(s) => println!("raw PUT If-Match(current etag): {s} — {}", if (200..300).contains(&s) { "accepted" } else { "refused" }),
                Err(e) => println!("raw PUT If-Match(current etag): error {e}"),
            }
        }
        None => println!("raw PUT If-Match(current etag): skipped, the server gave no ETag"),
    }
}

fn b64(s: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// ---------------------------------------------------------------- fs

async fn fs(dir: &str) -> Result<(), String> {
    let root = std::path::Path::new(dir).join(run_id());
    let root_s = root.to_string_lossy().to_string();
    let tmp = root.join(".tmp").to_string_lossy().to_string();
    let op = Operator::new(services::Fs::default().root(&root_s).atomic_write_dir(&tmp))
        .map_err(|e| e.to_string())?;
    println!("fs root {root_s} (atomic_write_dir {tmp})");
    print_caps(&op);

    let r = async {
        conditional_suite(&op).await?;
        torn_read_check(&op).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&root);
    println!("cleanup: {}", if root.exists() { "FOLDER LEFT BEHIND" } else { "removed" });
    r
}

/// Rewrites a 16 MiB file between two contents while another task keeps reading it.
/// A reader that ever sees a mix, a short file or an error means the replace is not atomic.
async fn torn_read_check(op: &Operator) -> Result<(), String> {
    const SIZE: usize = 16 << 20;
    let a = vec![b'A'; SIZE];
    let b = vec![b'B'; SIZE];
    op.write("big.bin", a.clone()).await.map_err(|e| e.to_string())?;

    let reader = op.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_r = stop.clone();
    let reads = tokio::spawn(async move {
        let (mut ok, mut torn, mut errors) = (0, 0, 0);
        while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
            match reader.read("big.bin").await {
                Ok(buf) => {
                    let v = buf.to_vec();
                    let whole = v.len() == SIZE && (v.iter().all(|&c| c == b'A') || v.iter().all(|&c| c == b'B'));
                    if whole { ok += 1 } else { torn += 1 }
                }
                Err(_) => errors += 1,
            }
        }
        (ok, torn, errors)
    });
    // Windows refuses to rename over a file another handle has open (os error 5), so a replace
    // under a live reader is retried; how often that happens is part of the answer.
    let (mut denied, mut gave_up) = (0, 0);
    for i in 0..10 {
        let body = if i % 2 == 0 { b.clone() } else { a.clone() };
        let mut tries = 0;
        loop {
            match op.write("big.bin", body.clone()).await {
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::PermissionDenied && tries < 40 => {
                    denied += 1;
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    gave_up += 1;
                    break;
                }
                Err(e) => {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(e.to_string());
                }
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (ok, torn, errors) = reads.await.map_err(|e| e.to_string())?;
    println!(
        "atomic replace, 10 rewrites of 16 MiB under a reader: {ok} whole reads, {torn} torn, {errors} read errors — {}",
        if torn == 0 && errors == 0 { "OK" } else if torn == 0 { "no torn reads, but reads failed during the rename" } else { "NOT ATOMIC" }
    );
    println!("  replace refused while the reader held the file: {denied} times (retried), gave up on {gave_up} of 10");
    Ok(())
}

// ---------------------------------------------------------------- shared

fn print_caps(op: &Operator) {
    let c = op.info().capability();
    println!(
        "capabilities: write_with_if_match={} write_with_if_none_match={} write_with_if_not_exists={} \
         delete={} list={} stat={} read_with_if_match={} rename={}",
        c.write_with_if_match(),
        c.write_with_if_none_match(),
        c.write_with_if_not_exists(),
        c.delete(),
        c.list(),
        c.stat(),
        c.read_with_if_match(),
        c.rename(),
    );
}

fn outcome<T>(r: opendal::Result<T>) -> String {
    match r {
        Ok(_) => "accepted".into(),
        Err(e) if e.kind() == ErrorKind::ConditionNotMatch => "ConditionNotMatch (refused)".into(),
        Err(e) if e.kind() == ErrorKind::Unsupported => "Unsupported".into(),
        Err(e) => format!("error: {e}"),
    }
}

/// Basic operations, then the conditional writes SyncKit needs to never overwrite another device.
async fn conditional_suite(op: &Operator) -> Result<(), String> {
    op.write("a.txt", "one").await.map_err(|e| format!("write: {e}"))?;
    let meta = op.stat("a.txt").await.map_err(|e| format!("stat: {e}"))?;
    let etag = meta.etag().map(str::to_owned);
    println!(
        "write + stat: ok; etag={} last_modified={:?} size={}",
        etag.as_deref().unwrap_or("none"),
        meta.last_modified(),
        meta.content_length()
    );
    let listed = op.list("/").await.map_err(|e| format!("list: {e}"))?;
    println!("list: {} entries", listed.len());

    if let Some(tag) = &etag {
        println!("write if_match(current etag): {}", outcome(op.write_with("a.txt", "two").if_match(tag).await));
    }
    println!(
        "write if_match(stale etag): {}",
        outcome(op.write_with("a.txt", "three").if_match("\"stale-etag\"").await)
    );
    println!(
        "write if_not_exists on an existing file: {}",
        outcome(op.write_with("a.txt", "four").if_not_exists(true).await)
    );
    println!(
        "write if_none_match(*) on an existing file: {}",
        outcome(op.write_with("a.txt", "five").if_none_match("*").await)
    );
    let now = op.read("a.txt").await.map_err(|e| format!("read: {e}"))?.to_vec();
    println!("content now: {:?}", String::from_utf8_lossy(&now));

    op.delete("a.txt").await.map_err(|e| format!("delete: {e}"))?;
    println!("delete: ok");
    Ok(())
}

// ---------------------------------------------------------------- cond60

fn show<T: std::fmt::Debug>(label: &str, r: opendal::Result<T>) {
    match r {
        Ok(v) => println!("{label}: Ok({v:?})"),
        Err(e) => println!("{label}: Err kind={:?} message={}", e.kind(), e.to_string().lines().next().unwrap_or("")),
    }
}

/// A raw one-answer-per-connection HTTP server for the cases dav-server cannot stage:
/// redirects, and a refusal sent back without reading the request body.
fn serve_raw(read_body: bool, handler: impl Fn(&str, &[(String, String)], &[u8]) -> String + Send + 'static) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = &handler;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() { continue; }
            let mut headers = Vec::new();
            let mut h = String::new();
            while reader.read_line(&mut h).map_or(0, |n| n) > 2 {
                if let Some((k, v)) = h.split_once(':') { headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string())); }
                h.clear();
            }
            let mut body = Vec::new();
            if read_body {
                let len: usize = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                body = vec![0; len];
                let _ = reader.read_exact(&mut body);
            }
            let _ = (&stream).write_all(handler(&line, &headers, &body).as_bytes());
        }
    });
    format!("http://{addr}")
}

async fn cond60() -> Result<(), String> {
    // 1) A real dav-server through OpenDAL 0.60.
    let dir = std::env::temp_dir().join(run_id());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let url = serve_dav(dir.clone()).await?;
    let root = format!("/{}/", run_id());
    let op = Operator::new(services::Webdav::default().endpoint(&url).root(&root)).map_err(|e| e.to_string())?;
    print_caps(&op);
    conditional_suite(&op).await?;

    // Conditional delete: a stale tag must refuse and keep the file; the current tag must delete.
    op.write("del.txt", "data").await.map_err(|e| e.to_string())?;
    let tag = op.stat("del.txt").await.map_err(|e| e.to_string())?.etag().map(str::to_owned).unwrap_or_default();
    show("delete if_match(stale)", op.delete_with("del.txt").if_match("\"stale-etag\"").await);
    show("  file still there?", op.stat("del.txt").await.map(|m| m.content_length()));
    show("delete if_match(current)", op.delete_with("del.txt").if_match(&tag).await);
    show("  file gone?", op.stat("del.txt").await.map(|m| m.content_length()));

    // if_not_exists on a missing file, twice.
    show("write if_not_exists(new)", op.write_with("new.txt", "a").if_not_exists(true).await.map(|_| ()));
    show("write if_not_exists(again)", op.write_with("new.txt", "b").if_not_exists(true).await.map(|_| ()));
    show("  content", op.read("new.txt").await.map(|b| String::from_utf8_lossy(&b.to_vec()).into_owned()));

    // A write into a folder nobody made.
    show("write deep/nested/file.txt (no create_dir)", op.write_with("deep/nested/file.txt", "x").if_not_exists(true).await.map(|_| ()));
    show("  read back", op.read("deep/nested/file.txt").await.map(|b| String::from_utf8_lossy(&b.to_vec()).into_owned()));

    // A weak form of the current tag, as Apache hands out for a fresh file.
    op.write("weak.txt", "one").await.map_err(|e| e.to_string())?;
    let tag = op.stat("weak.txt").await.map_err(|e| e.to_string())?.etag().map(str::to_owned).unwrap_or_default();
    let weak = format!("W/{tag}");
    show(&format!("write if_match({weak})"), op.write_with("weak.txt", "two").if_match(&weak).await.map(|_| ()));
    show("  content after weak-tag write", op.read("weak.txt").await.map(|b| String::from_utf8_lossy(&b.to_vec()).into_owned()));

    // 2) Redirects: a same-origin 302 and a cross-origin 302, for PUT and DELETE.
    //    The target answers 204, so a follow that turns PUT/DELETE into a GET looks like success.
    let elsewhere = serve_raw(true, |_, _, _| "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nmoved".into());
    for (label, loc) in [("same-origin", "/moved/file.txt".to_string()), ("cross-origin", format!("{elsewhere}/moved/file.txt"))] {
        let loc2 = loc.clone();
        let redir = serve_raw(true, move |line, _, _| {
            if line.contains("/moved/") {
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".into()
            } else {
                format!("HTTP/1.1 302 Found\r\nLocation: {loc2}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            }
        });
        let rop = Operator::new(services::Webdav::default().endpoint(&redir).root("/sync/")).map_err(|e| e.to_string())?;
        show(&format!("write under a 302 to {label}"), rop.write_with("file.txt", "x").if_not_exists(true).await.map(|_| ()));
        show(&format!("delete under a 302 to {label}"), rop.delete("file.txt").await.map(|_| ()));
    }

    // 3) A server that refuses from the headers alone and closes without reading the body:
    //    must surface as ConditionNotMatch, not as a lost connection.
    let refusing = serve_raw(false, |line, _, _| {
        let _ = line;
        "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
    });
    let fop = Operator::new(services::Webdav::default().endpoint(&refusing).root("/sync/")).map_err(|e| e.to_string())?;
    show("write refused unread (412, close)", fop.write_with("file.txt", "0123456789").if_match("\"x\"").await.map(|_| ()));

    // 4) A 401 answer: what kind/message OpenDAL gives (SyncKit's dal.rs looks for "status: 401" in the text).
    let unauth = serve_raw(true, |_, _, _| "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into());
    let uop = Operator::new(services::Webdav::default().endpoint(&unauth).root("/sync/")).map_err(|e| e.to_string())?;
    show("stat under a 401", uop.stat("file.txt").await.map(|m| m.content_length()));

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
