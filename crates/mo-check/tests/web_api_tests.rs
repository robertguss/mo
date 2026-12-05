#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use mo_check::{CheckStage, LoadOptions, StageOutput, run_stage};
use mo_def::ErrorCode;

const RESOURCE_API: &str = r#"
module Main
use Api
use Json

struct Principal
  name: Text
end

enum AuthError
  Denied
end

struct JobInput
  label: Text
end

api
  sqlite db from "data.db"
  sqlite cache from "state/cache.db"
  auth Principal via authenticate
  wrap outer
  get "/account" account
  scope "/public"
    wrap inner
    get "/profile" profile
  end
  status Denied = 401
  job "index.start" boot every start
  job "index.refresh" refresh every 0xA.minutes
  job "index.add" index_entry
end

fn authenticate(_db: Sqlite.Database, _req: Api.Request, _env: Env) : Result(Principal, AuthError)
  Error(Denied)
end

fn account(_member: Principal, _cache: Sqlite.Database) : Unit
  Unit
end

fn profile(_viewer: Option(Principal), _db: Sqlite.Database) : Unit
  Unit
end

fn outer(req: Api.Request, next: fn(Api.Request) : Api.Response, _clock: Clock, _db: Sqlite.Database) : Api.Response
  next(req)
end

fn inner(_req: Api.Request, _next: fn(Api.Request) : Api.Response) : Api.Response
  Api.text_response(200, "profile")
end

fn boot(_payload: Bytes, _db: Sqlite.Database) : Unit
  Unit
end

fn refresh(_payload: Json, _cache: Sqlite.Database, _clock: Clock) : Result(Unit, AuthError)
  Ok(Unit)
end

fn index_entry(_payload: JobInput, _cache: Sqlite.Database) : Unit
  Unit
end
"#;

struct ResourceApiFixture(PathBuf);

impl ResourceApiFixture {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let pid = std::process::id();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mo-check-resource-api-{pid}-{id}"));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    fn check(&self, source: &str) -> io::Result<StageOutput> {
        let entry = self.0.join("main.mo");
        fs::write(&entry, source)?;
        let path = entry
            .to_str()
            .ok_or_else(|| io::Error::other("fixture path must be UTF-8"))?;
        Ok(run_stage(path, &LoadOptions::default(), CheckStage::Full))
    }

    fn rejects(&self, cases: &[(&str, &str, ErrorCode, &str)]) -> io::Result<()> {
        for &(original, replacement, code, message) in cases {
            assert_eq!(RESOURCE_API.matches(original).count(), 1, "{original}");
            let out = self.check(&RESOURCE_API.replacen(original, replacement, 1))?;
            assert!(out.program.is_none(), "{replacement}");
            let diagnostics = out.diags.items();
            assert_eq!(diagnostics.len(), 1, "{replacement}: {diagnostics:?}");
            assert_eq!(diagnostics[0].code, code, "{replacement}");
            assert_eq!(
                diagnostics[0].message.as_str_lossy(),
                message,
                "{replacement}"
            );
        }
        Ok(())
    }
}

impl Drop for ResourceApiFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn accepts_typed_auth_with_sqlite_middleware_and_jobs() -> io::Result<()> {
    let out = ResourceApiFixture::new()?.check(RESOURCE_API)?;
    assert!(out.program.is_some(), "{:?}", out.diags.items());
    assert!(out.diags.items().is_empty(), "{:?}", out.diags.items());
    Ok(())
}

#[test]
fn rejects_invalid_auth_principals_and_signatures() -> io::Result<()> {
    ResourceApiFixture::new()?.rejects(&[
        (
            "auth Principal via authenticate",
            "auth Int via authenticate",
            ErrorCode::ApiBlock,
            "an api auth principal must be a concrete struct or enum",
        ),
        (
            "Result(Principal, AuthError)",
            "Result(Int, AuthError)",
            ErrorCode::ApiBlock,
            "an api auth function must return Result(Principal, E)",
        ),
        (
            "_req: Api.Request, _env: Env",
            "_req: Api.Request, _other_req: Api.Request",
            ErrorCode::ApiBlock,
            "an api auth function takes Request twice",
        ),
        (
            "_member: Principal, _cache:",
            "_member: Principal, _viewer: Option(Principal), _cache:",
            ErrorCode::ApiRoute,
            "an api route handler takes the auth principal twice",
        ),
    ])
}

#[test]
fn rejects_invalid_sqlite_bindings_for_api_handlers() -> io::Result<()> {
    ResourceApiFixture::new()?.rejects(&[
        (
            "sqlite cache from",
            "sqlite db from",
            ErrorCode::ApiBlock,
            "an api block declares two sqlite clauses with the same name",
        ),
        (
            "authenticate(_db:",
            "authenticate(_missing:",
            ErrorCode::ApiBlock,
            "an api auth Sqlite.Database parameter has no matching sqlite clause",
        ),
        (
            "account(_member: Principal, _cache:",
            "account(_member: Principal, _missing:",
            ErrorCode::ApiRoute,
            "an api route Sqlite.Database parameter has no matching sqlite clause",
        ),
        (
            "_clock: Clock, _db: Sqlite.Database) : Api.Response",
            "_clock: Clock, _missing: Sqlite.Database) : Api.Response",
            ErrorCode::ApiBlock,
            "an api wrap Sqlite.Database parameter has no matching sqlite clause",
        ),
        (
            "boot(_payload: Bytes, _db: Sqlite.Database",
            "boot(_payload: Bytes, _db: Sqlite.Database, db: Sqlite.Database",
            ErrorCode::ApiBlock,
            "an api job handler takes the same sqlite database twice",
        ),
    ])
}

#[test]
fn rejects_invalid_scoped_middleware_signatures() -> io::Result<()> {
    ResourceApiFixture::new()?.rejects(&[
        (
            "_next: fn(Api.Request) : Api.Response",
            "_next: fn(Api.Request) : Unit",
            ErrorCode::ApiBlock,
            "an api wrap handler must take req: Api.Request and next: fn(Api.Request) : Api.Response first and return Api.Response",
        ),
        (
            "inner(_req: Api.Request, _next: fn(Api.Request) : Api.Response)",
            "inner(_req: Api.Request, _next: fn(Api.Request) : Api.Response, _label: Text)",
            ErrorCode::ApiBlock,
            "an api wrap handler has an unsupported parameter",
        ),
    ])
}

#[test]
fn rejects_invalid_job_schedules_and_signatures() -> io::Result<()> {
    ResourceApiFixture::new()?.rejects(&[
        (
            "job \"index.add\"",
            "job \"index.refresh\"",
            ErrorCode::ApiBlock,
            "an api block declares two jobs with the same name",
        ),
        (
            "every 0xA.minutes",
            "every 10",
            ErrorCode::ApiBlock,
            "an api job schedule must be a positive integer duration such as 15.minutes",
        ),
        (
            "every 0xA.minutes",
            "every 10.milliseconds",
            ErrorCode::ApiBlock,
            "an api job schedule unit must be seconds, minutes, hours or days",
        ),
        (
            "every 0xA.minutes",
            "every 0.minutes",
            ErrorCode::ApiBlock,
            "an api job interval must be at least 1",
        ),
        (
            "every 0xA.minutes",
            "every 9223372036854775807.days",
            ErrorCode::ApiBlock,
            "an api job interval must be a positive integer duration in range",
        ),
        (
            "index_entry\nend",
            "index_entry every start\nend",
            ErrorCode::ApiBlock,
            "a scheduled or startup job payload must be Bytes or Json",
        ),
        (
            "index_entry\nend",
            "index_entry every 1.second\nend",
            ErrorCode::ApiBlock,
            "a scheduled or startup job payload must be Bytes or Json",
        ),
        (
            "Result(Unit, AuthError)",
            "Result(Unit, Bytes)",
            ErrorCode::ApiBlock,
            "an api job error type lacks the Text ability",
        ),
    ])
}
