module Inspect
expose InspectView(..), summary, table, tree, key_values, diff, to_json, render_json
use Json

## Structured custom inspector projections rendered by `--admin-socket`, `/__mo`, and `mo rewind`.
enum InspectView
  Summary(text: Text)
  Table(title: Text, columns: List(Text), rows: List(List(Text)))
  Tree(label: Text, children: List(InspectView))
  KeyValues(title: Text, entries: List((Text, Text)))
  Diff(before: Text, after: Text)
end

## A single-line summary projection.
fn summary(text: Text) : InspectView
  Summary(text: text)
end

## A tabular projection with named columns and text rows.
fn table(title: Text, columns: List(Text), rows: List(List(Text))) : InspectView
  Table(title: title, columns: columns, rows: rows)
end

## A hierarchical tree projection.
fn tree(label: Text, children: List(InspectView)) : InspectView
  Tree(label: label, children: children)
end

## A key-value property list projection.
fn key_values(title: Text, entries: List((Text, Text))) : InspectView
  KeyValues(title: title, entries: entries)
end

## A before-and-after diff projection.
fn diff(before: Text, after: Text) : InspectView
  Diff(before: before, after: after)
end

## Encodes an InspectView as a Json value.
fn to_json(view: InspectView) : Json
  case view
    Summary(text: text): Json.Object({"kind": Json.String("summary"), "text": Json.String(text)})
    Table(title: title, columns: columns, rows: rows):
      var cols: List(Json) = []
      for c in columns
        cols = cols.append(Json.String(c))
      end
      var row_items: List(Json) = []
      for r in rows
        var cells: List(Json) = []
        for cell in r
          cells = cells.append(Json.String(cell))
        end
        row_items = row_items.append(Json.Array(cells))
      end
      Json.Object({
        "kind": Json.String("table"),
        "title": Json.String(title),
        "columns": Json.Array(cols),
        "rows": Json.Array(row_items)
      })
    Tree(label: label, children: children):
      var child_items: List(Json) = []
      for ch in children
        child_items = child_items.append(to_json(ch))
      end
      Json.Object({
        "kind": Json.String("tree"),
        "label": Json.String(label),
        "children": Json.Array(child_items)
      })
    KeyValues(title: title, entries: entries):
      var items: List(Json) = []
      for entry in entries
        items = items.append(Json.Array([Json.String(entry.0), Json.String(entry.1)]))
      end
      Json.Object({
        "kind": Json.String("key_values"),
        "title": Json.String(title),
        "entries": Json.Array(items)
      })
    Diff(before: before, after: after): Json.Object({
      "kind": Json.String("diff"),
      "before": Json.String(before),
      "after": Json.String(after)
    })
  end
end

## Renders an InspectView as canonical JSON text for live control-plane and rewind tools.
fn render_json(view: InspectView) : Text
  examples
    Inspect.render_json(Inspect.summary("ok")) == "{\"kind\":\"summary\",\"text\":\"ok\"}"
  end

  Json.to_text(to_json(view))
end

test "inspect views encode to valid json"
  t = Inspect.table("Pages", ["id", "keys"], [["1", "42"]])
  assert Inspect.render_json(t).contains?("\"kind\":\"table\"")
  assert Inspect.render_json(t).contains?("\"title\":\"Pages\"")
  tr = Inspect.tree("root", [Inspect.summary("leaf")])
  assert Inspect.render_json(tr).contains?("\"kind\":\"tree\"")
  kv = Inspect.key_values("Stats", [("hits", "10")])
  assert Inspect.render_json(kv).contains?("\"kind\":\"key_values\"")
  d = Inspect.diff("old", "new")
  assert Inspect.render_json(d).contains?("\"kind\":\"diff\"")
end
