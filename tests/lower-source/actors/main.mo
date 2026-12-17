module Main
use HttpServer
use Web

struct Quota
  used: Int
end

enum QuotaError
  Denied
end

durable actor Limiter
  state Quota = Quota(used: 0)
  calls acquire, used, reset_quota
  every 30.seconds decay

  promise
    after.used >= 0
  end

  promise on acquire
    after.used >= before.used
  end
end

fn acquire(state: Quota, _now: Time, cost: Int) : Result((Quota, Int), QuotaError)
  return Error(Denied) if cost < 0 or state.used + cost > 5
  next = state.used + cost
  Ok((Quota(used: next), next))
end

fn used(state: Quota, _now: Time) : Int
  state.used
end

fn reset_quota(_state: Quota, _now: Time) : (Quota, Unit)
  (Quota(used: 0), Unit)
end

fn decay(state: Quota, _now: Time) : Quota
  if state.used > 0: Quota(used: state.used - 1) else: state
end

struct App
  lim: Limiter
end

fn quota_error_response(err: QuotaError) : HttpServer.Response
  case err
    Denied: Web.domain_error(429, err)
  end
end

fn build_router() : Web.Router(App)
  Web.new[App]().post(
    "/acquire/:cost",
    fn(app, wctx)
      cost = case Web.path_int(wctx, "cost")
        Ok(n): n
        Error(e): return Web.param_error_response(e)
      end
      Web.json_result(post_acquire(app.lim, cost), 200, quota_error_response)
    end
  ).get("/used", fn(app, _wctx) HttpServer.json_status(200, get_used(app.lim)) end)
end

fn post_acquire(lim: Limiter, cost: Int) : Result(Int, QuotaError)
  lim.acquire(cost)
end

fn get_used(lim: Limiter) : Int
  lim.used
end

test "pure handler functions match Lean"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "bad time"
  s0 = Quota(used: 0)
  assert acquire(s0, t0, 3) == Ok((Quota(used: 3), 3))
  assert acquire(Quota(used: 4), t0, 2) == Error(Denied)
  assert decay(Quota(used: 2), t0) == Quota(used: 1)
end

test "actor handle dot calls and timer advance"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "bad time"
  lim = Actor.start_at(Limiter, t0)
  assert lim.acquire(3) == Ok(3)
  assert lim.acquire(3) == Error(Denied)
  assert lim.used == 3
  Actor.advance(lim, 30.seconds)
  assert lim.used == 2
  lim.reset_quota
  assert lim.used == 0
end

test "actor composition with Web.handle and Actor.send"
  lim = Actor.start(Limiter)
  router = build_router()
  app = App(lim: lim)
  assert Web.handle(router, app, HttpServer.post("/acquire/4")).status == 200
  assert Web.handle(router, app, HttpServer.post("/acquire/2")).status == 429
  assert Web.handle(router, app, HttpServer.get("/used")).body_text == Some("4")
  Actor.crash(lim)
  assert Actor.send(lim, Limiter.used) == Error(ServiceDown)
  Actor.restart(lim)
  assert Actor.send(lim, Limiter.used) == Ok(3)
end
