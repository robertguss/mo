#![forbid(unsafe_code)]

#[cfg(unix)]
mod support;

#[cfg(all(unix, test))]
mod unix_tests {
    use std::error::Error;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn mo_bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_mo"))
    }

    fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mo-api-pillar1-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    struct ServeGuard {
        child: Child,
        dir: PathBuf,
    }

    impl Drop for ServeGuard {
        fn drop(&mut self) {
            let _ = super::support::stop_server(&mut self.child);
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn wait_ready_port(ready_path: &Path, child: &mut Child) -> Result<u16, Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read_to_string(ready_path)
                && let Some(idx) = raw.find("\"port\":")
            {
                let rest = &raw[idx + 7..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(port) = digits.parse::<u16>() {
                    return Ok(port);
                }
            }
            if let Some(status) = child.try_wait()? {
                let mut err_buf = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err_buf);
                }
                return Err(format!("mo serve exited early with {status}: {err_buf}").into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("timed out waiting for mo serve ready file".into())
    }

    fn start_api_server(
        tag: &str,
        src: &str,
        workers: u32,
    ) -> Result<(u16, ServeGuard), Box<dyn Error>> {
        let dir = temp_dir(tag)?;
        let main_mo = dir.join("main.mo");
        let ready_file = dir.join("ready.json");
        fs::write(&main_mo, src)?;

        let mut child = Command::new(mo_bin())
            .arg("serve")
            .arg(&main_mo)
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg("0")
            .arg("--workers")
            .arg(workers.to_string())
            .arg("--data")
            .arg(&dir)
            .arg("--ready-file")
            .arg(&ready_file)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;

        let port = match wait_ready_port(&ready_file, &mut child) {
            Ok(p) => p,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        Ok((port, ServeGuard { child, dir }))
    }

    fn http_request(
        port: u16,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(u16, String), Box<dyn Error>> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let payload = body.unwrap_or("");
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        if body.is_some() {
            req.push_str(payload);
        }
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let mut raw = String::new();
        stream.read_to_string(&mut raw)?;
        let Some((hdrs, bdy)) = raw.split_once("\r\n\r\n") else {
            return Err(format!("malformed HTTP response: {raw}").into());
        };
        let status = hdrs
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or("missing status code")?;
        Ok((status, bdy.to_string()))
    }

    fn read_keepalive_response(
        reader: &mut BufReader<TcpStream>,
    ) -> Result<(u16, String), Box<dyn Error>> {
        let mut status_line = String::new();
        if reader.read_line(&mut status_line)? == 0 {
            return Err("unexpected EOF reading status line".into());
        }
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("invalid HTTP status line")?;
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Err("unexpected EOF reading headers".into());
            }
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse::<usize>()?;
            }
        }
        let mut buf = vec![0u8; content_len];
        reader.read_exact(&mut buf)?;
        Ok((status, String::from_utf8(buf)?))
    }

    #[test]
    fn mo_serve_persistent_multiworker_actor_and_job_actor() -> Result<(), Box<dyn Error>> {
        let src = r##"module Main
use Json

struct State
  http: Int
  jobs: Int
end

actor Counter
  state State = State(http: 0, jobs: 0)
  calls inc_http, inc_job, snapshot
end

fn inc_http(s: State, _now: Time) : (State, Int)
  next = State(http: s.http + 1, jobs: s.jobs)
  (next, next.http)
end

fn inc_job(s: State, _now: Time) : (State, Unit)
  (State(http: s.http, jobs: s.jobs + 1), Unit)
end

fn snapshot(s: State, _now: Time) : Text
  "#{s.http}:#{s.jobs}"
end

api
  port 0
  actor counter: Counter
  job "tick" tick_job every 1.second
  post "/inc" handle_inc
  get "/state" handle_state
end

fn tick_job(_payload: Json, counter: Counter) : Unit
  counter.inc_job
end

fn handle_inc(counter: Counter) : Text
  "#{counter.inc_http}"
end

fn handle_state(counter: Counter) : Text
  counter.snapshot
end

fn main() : Int
  0
end
"##;

        let (port, _guard) = start_api_server("actors", src, 4)?;

        let (st1, b1) = http_request(port, "POST", "/inc", Some("{}"))?;
        let (st2, b2) = http_request(port, "POST", "/inc", Some("{}"))?;
        let (st3, b3) = http_request(port, "POST", "/inc", Some("{}"))?;
        assert_eq!((st1, b1.as_str()), (200, "\"1\""));
        assert_eq!((st2, b2.as_str()), (200, "\"2\""));
        assert_eq!((st3, b3.as_str()), (200, "\"3\""));

        let mut threads = Vec::new();
        for _ in 0..4 {
            threads.push(std::thread::spawn(move || -> Result<(), String> {
                for _ in 0..5 {
                    let (st, _) = http_request(port, "POST", "/inc", Some("{}"))
                        .map_err(|e| e.to_string())?;
                    if st != 200 {
                        return Err(format!("expected 200, got {st}"));
                    }
                }
                Ok(())
            }));
        }
        for th in threads {
            th.join().map_err(|_| "worker test thread panicked")??;
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_job = false;
        while Instant::now() < deadline {
            let (st, body) = http_request(port, "GET", "/state", None)?;
            assert_eq!(st, 200);
            let unquoted = body.trim_matches('"');
            let Some((http_s, job_s)) = unquoted.split_once(':') else {
                return Err(format!("unexpected /state body: {body}").into());
            };
            let http_n: i64 = http_s.parse()?;
            let job_n: i64 = job_s.parse()?;
            assert_eq!(http_n, 23, "lost concurrent HTTP actor increments: {body}");
            if job_n >= 1 {
                saw_job = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            saw_job,
            "scheduled job never incremented shared actor within 5s"
        );
        Ok(())
    }

    #[test]
    fn mo_serve_keepalive_does_not_starve_workers_or_sleep_on_accept() -> Result<(), Box<dyn Error>>
    {
        let src = r##"module Main

api
  port 0
  get "/ping" ping
end

fn ping() : Text
  "pong"
end

fn main() : Int
  0
end
"##;

        let (port, _guard) = start_api_server("keepalive", src, 2)?;

        let mut parked = Vec::new();
        for _ in 0..6 {
            let stream = TcpStream::connect(("127.0.0.1", port))?;
            stream.set_nodelay(true)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut reader = BufReader::new(stream);
            {
                let s = reader.get_mut();
                s.write_all(
                    format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
                )?;
                s.flush()?;
            }
            let (st, body) = read_keepalive_response(&mut reader)?;
            assert_eq!((st, body.as_str()), (200, "\"pong\""));
            parked.push(reader);
        }

        let t0 = Instant::now();
        for _ in 0..10 {
            let (st, body) = http_request(port, "GET", "/ping", None)?;
            assert_eq!((st, body.as_str()), (200, "\"pong\""));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "10 fresh requests with 6 parked keep-alives took too long: {elapsed:?}"
        );

        let r0 = &mut parked[0];
        r0.get_mut().write_all(
            format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )?;
        r0.get_mut().flush()?;
        let (st_ka, body_ka) = read_keepalive_response(r0)?;
        assert_eq!((st_ka, body_ka.as_str()), (200, "\"pong\""));

        Ok(())
    }

    #[test]
    fn mo_serve_sqlite_pool_rolls_back_aborted_transactions() -> Result<(), Box<dyn Error>> {
        let src = r##"module Main

api
  port 0
  sqlite db from "pool.db"
  post "/init" handle_init
  post "/abort" handle_abort
  post "/commit" handle_commit
  get "/count" handle_count
end

fn handle_init(db: Sqlite.Database) : Text
  case db.run("CREATE TABLE IF NOT EXISTS items (v TEXT NOT NULL)", [])
    Ok(_): "ok"
    Error(_): stop "init sql failed"
  end
end

fn handle_abort(db: Sqlite.Database) : Text
  case db.run("BEGIN IMMEDIATE", [])
    Ok(_): Unit
    Error(_): stop "begin failed"
  end
  case db.run("INSERT INTO items (v) VALUES (?1)", [Sqlite.String("rolled_back")])
    Ok(_): Unit
    Error(_): stop "insert failed"
  end
  stop "intentional handler abort"
end

fn handle_commit(db: Sqlite.Database) : Text
  case db.run("BEGIN IMMEDIATE", [])
    Ok(_): Unit
    Error(_): stop "begin failed"
  end
  case db.run("INSERT INTO items (v) VALUES (?1)", [Sqlite.String("committed")])
    Ok(_): Unit
    Error(_): stop "insert failed"
  end
  case db.run("COMMIT", [])
    Ok(_): "committed"
    Error(_): stop "commit failed"
  end
end

fn handle_count(db: Sqlite.Database) : Text
  case db.query("SELECT count(*) FROM items", [])
    Ok(rows):
      case rows.rows.get(0)
        Some(row):
          case row.get(0)
            Some(Sqlite.Integer(n)): "#{n}"
            Some(Sqlite.Null): "0"
            Some(Sqlite.Real(_)): "0"
            Some(Sqlite.String(_)): "0"
            Some(Sqlite.Blob(_)): "0"
            None: "0"
          end
        None: "0"
      end
    Error(_): stop "query failed"
  end
end

fn main() : Int
  0
end
"##;

        let (port, _guard) = start_api_server("sqlite_pool", src, 1)?;

        let (st_init, b_init) = http_request(port, "POST", "/init", Some("{}"))?;
        assert_eq!((st_init, b_init.as_str()), (200, "\"ok\""));

        let (st_abort1, _) = http_request(port, "POST", "/abort", Some("{}"))?;
        assert_eq!(st_abort1, 500);

        let (st_commit, b_commit) = http_request(port, "POST", "/commit", Some("{}"))?;
        assert_eq!(
            (st_commit, b_commit.as_str()),
            (200, "\"committed\""),
            "pooled connection after aborted transaction must auto-rollback cleanly"
        );

        let (st_abort2, _) = http_request(port, "POST", "/abort", Some("{}"))?;
        assert_eq!(st_abort2, 500);

        let (st_count, b_count) = http_request(port, "GET", "/count", None)?;
        assert_eq!(
            (st_count, b_count.as_str()),
            (200, "\"1\""),
            "aborted inserts must have rolled back cleanly"
        );

        Ok(())
    }

    #[test]
    fn static_files_keep_their_media_types_cache_rules_and_head_metadata()
    -> Result<(), Box<dyn Error>> {
        let source = r#"module Main
api
  cors "https://app.test"
  static "/assets" from "public"
end
"#;
        let (port, guard) = start_api_server("static-cache", source, 2)?;
        let public = guard.dir.join("public");
        fs::create_dir(&public)?;
        let payload = "contents\n";
        let cases = [
            (
                "manifest.webmanifest",
                "manifest.webmanifest",
                "application/manifest+json",
            ),
            (
                "entry-DE42CA98.mjs",
                "entry-DE42CA98.mjs",
                "text/javascript; charset=utf-8",
            ),
            (
                "page.a7890F12.css",
                "page.a7890F12.css",
                "text/css; charset=utf-8",
            ),
            ("index.html", "index.html", "text/html; charset=utf-8"),
            ("entry.js.map", "entry.js.map", "application/json"),
            ("logo.svg", "logo.svg", "image/svg+xml"),
            ("image.PNG", "image.PNG", "image/png"),
            ("photo.JPEG", "photo.JPEG", "image/jpeg"),
            ("cover.webp", "cover.webp", "image/webp"),
            ("favicon.ico", "favicon.ico", "image/x-icon"),
            ("modern.woff2", "modern.woff2", "font/woff2"),
            ("legacy.woff", "legacy.woff", "font/woff"),
            (
                "release notes.txt",
                "release%20notes.txt",
                "text/plain; charset=utf-8",
            ),
            ("opaque.bin", "opaque.bin", "application/octet-stream"),
        ];
        let exchange = |method: &str, path: &str, extra: &str| -> Result<String, Box<dyn Error>> {
            let mut socket = TcpStream::connect(("127.0.0.1", port))?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            socket.set_write_timeout(Some(Duration::from_secs(5)))?;
            write!(
                socket,
                "{method} /assets/{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{extra}\r\n"
            )?;
            let mut response = String::new();
            socket.read_to_string(&mut response)?;
            Ok(response)
        };
        for (filename, url, kind) in cases {
            fs::write(public.join(filename), payload)?;
            let response = exchange("GET", url, "")?;
            let (headers, body) = response.split_once("\r\n\r\n").ok_or("HTTP response")?;
            assert!(headers.starts_with("HTTP/1.1 200 "), "{response}");
            assert!(
                headers.contains(&format!("Content-Type: {kind}\r\n")),
                "{response}"
            );
            assert!(
                headers.contains("Access-Control-Allow-Origin: https://app.test"),
                "{response}"
            );
            assert!(
                headers.contains("X-Content-Type-Options: nosniff"),
                "{response}"
            );
            let cache = if url.contains("DE42CA98") || url.contains("a7890F12") {
                "public, max-age=31536000, immutable"
            } else {
                "public, max-age=0, must-revalidate"
            };
            assert!(headers.contains(cache), "{response}");
            assert_eq!(body, payload);

            if url == "release%20notes.txt" {
                let etag = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("ETag: "))
                    .ok_or("ETag")?;
                let head = exchange("HEAD", url, "")?;
                assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
                assert!(
                    head.contains(&format!("Content-Length: {}\r\n", payload.len())),
                    "{head}"
                );
                assert!(head.ends_with("\r\n\r\n"), "{head}");
                for validator in [format!("\"old\", W/{etag}"), "*".to_string()] {
                    let cached = exchange("GET", url, &format!("If-None-Match: {validator}\r\n"))?;
                    assert!(cached.starts_with("HTTP/1.1 304 "), "{cached}");
                    assert!(cached.ends_with("\r\n\r\n"), "{cached}");
                }
            }
        }
        assert!(exchange("GET", "absent.txt", "")?.starts_with("HTTP/1.1 404 "));
        assert!(
            exchange("POST", "index.html", "Content-Length: 0\r\n")?.starts_with("HTTP/1.1 405 ")
        );
        Ok(())
    }

    #[test]
    fn a_chunked_post_delivers_the_complete_body_to_the_handler() -> Result<(), Box<dyn Error>> {
        let source = r#"module Main
use Api

api
  post "/octets" body_size
end

fn body_size(request: Api.Request) : Int
  request.body.size
end
"#;
        let (port, _guard) = start_api_server("chunked-body", source, 1)?;
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(b"POST /octets HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert_eq!(
            response.split_once("\r\n\r\n").ok_or("HTTP response")?.1,
            "11"
        );
        Ok(())
    }
}
