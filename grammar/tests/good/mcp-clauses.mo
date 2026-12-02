## Syntax accepts mcp blocks in api and scope, plus mcp/tool/durable as names.
api
  actor counter: Counter

  mcp "/mcp"
    Counter.ping
    "named_call" Counter.pong
    tool "local_fn" handle_tool
    tool "mod_fn" Helpers.handle_tool
    tool "cap_fn" Host.Time.now
    handle_direct
  end

  scope "/v1"
    wrap require_auth

    mcp "/mcp"
      Counter.ping
      "scoped_fn" handle_scoped
    end
  end
end

mcp = 1
tool = 2
durable = 3
fn helper(mcp: Int, tool: Int, durable: Int) : Int
  mcp + tool + durable
end
