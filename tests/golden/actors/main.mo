module Main
use HttpServer
use Web

struct Limiter
  hits: Map(Text, Int)
  checks: Int
end

enum AppError
  RateLimited
  NegativeDelta
end

durable actor RateLimiter
  state Limiter = Limiter(hits: {}, checks: 0)
  calls allow, current_checks, adjust
  every 1.minute clear_window

  promise
    after.checks >= 0
  end

  promise on allow
    after.checks == before.checks + 1
  end
end

fn allow(state: Limiter, _now: Time, key: Text) : (Limiter, Bool)
  used = state.hits.get(key) or 0
  if used >= 2
    (Limiter(hits: state.hits, checks: state.checks + 1), false)
  else
    (Limiter(hits: state.hits.set(key, used + 1), checks: state.checks + 1), true)
  end
end

fn current_checks(state: Limiter, _now: Time) : Int
  state.checks
end

fn adjust(state: Limiter, _now: Time, delta: Int) : Result((Limiter, Int), AppError)
  return Error(NegativeDelta) if delta < 0
  next = state.checks + delta
  Ok((Limiter(hits: state.hits, checks: next), next))
end

fn clear_window(state: Limiter, _now: Time) : Limiter
  Limiter(hits: {}, checks: state.checks)
end

struct App
  limiter: RateLimiter
end

fn app_error_status(err: AppError) : Int
  case err
    RateLimited: 429
    NegativeDelta: 400
  end
end

fn app_error_response(err: AppError) : HttpServer.Response
  Web.domain_error(app_error_status(err), err)
end

fn build_router() : Web.Router(App)
  Web.new[App]().post(
    "/hit/:key",
    fn(app, wctx)
      key = case Web.path_param(wctx, "key")
        Ok(k): k
        Error(e): return Web.param_error_response(e)
      end
      Web.json_result(hit_key(app.limiter, key), 200, app_error_response)
    end
  ).get("/checks", fn(app, _wctx) HttpServer.json_status(200, get_checks(app.limiter)) end)
end

fn hit_key(limiter: RateLimiter, key: Text) : Result(Int, AppError)
  return Error(RateLimited) if not limiter.allow(key)
  Ok(limiter.current_checks)
end

fn get_checks(limiter: RateLimiter) : Int
  limiter.current_checks
end

test "actor calls, timers, crash/restart and web integration"
  limiter = Actor.start(RateLimiter)
  router = build_router()
  app = App(limiter: limiter)
  assert limiter.allow("ada")
  assert limiter.allow("ada")
  assert not limiter.allow("ada")
  assert limiter.current_checks == 3
  assert limiter.adjust(4) == Ok(7)
  assert limiter.adjust(-1) == Error(NegativeDelta)

  Actor.advance(limiter, 1.minute)
  assert limiter.allow("ada")

  assert Web.handle(router, app, HttpServer.post("/hit/ada")).status == 200
  assert Web.handle(router, app, HttpServer.post("/hit/ada")).status == 429
  assert Web.handle(router, app, HttpServer.get("/checks")).body_text == Some("10")

  fresh = App(limiter: Actor.start(RateLimiter))
  assert Web.handle(router, fresh, HttpServer.post("/hit/ada")).status == 200

  Actor.crash(limiter)
  assert Actor.send(limiter, RateLimiter.current_checks) == Error(ServiceDown)
  Actor.restart(limiter)
  assert Actor.send(limiter, RateLimiter.current_checks) == Ok(10)
end
