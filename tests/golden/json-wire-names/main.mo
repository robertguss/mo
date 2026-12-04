module Main
use Json

struct Event
  event_type: Text as "type"
  object_id: Option(Text) as "objectID"
  note: Option(Text)
  payload: Bytes as "raw_bytes"
end

struct Swapped
  first: Text as "second"
  second: Text as "first"
end

enum Status
  InProgress as "in_progress"
  V2Ready as "v2_ready"
  Custom(id: Text as "item_id", count: Option(Int)) as "custom_item"
end

fn main(console: Console)
  raw = Bytes.from_hex("0102ff") or stop "hex"
  ev = Event(event_type: "push", object_id: None, note: Some("ok"), payload: raw)
  console.print(Json.encode(ev))
  console.print("#{Json.decode_strict[Event](Json.encode(ev)) == Ok(ev)}")
  sch = Json.schema[Event]()
  console.print("#{sch.text_at("properties.type.type") == Some("string")}")
  console.print("#{sch.text_at("properties.raw_bytes.contentEncoding") == Some("base64url")}")
  console.print("#{sch.list_at("required") == Some([Json.String("type"), Json.String("raw_bytes")])}")

  sw = Swapped(first: "one", second: "two")
  console.print(Json.encode(sw))
  console.print("#{Json.decode_strict[Swapped]("{\"second\":\"one\",\"first\":\"two\"}") == Ok(sw)}")

  s1 = InProgress
  s2 = V2Ready
  s3 = Custom(id: "k1", count: None)
  console.print("#{Json.encode(s1)} #{Json.encode(s2)} #{Json.encode(s3)}")
  console.print("#{Json.decode_strict[Status]("{\"custom_item\":{\"item_id\":\"k1\"}}") == Ok(s3)}")

  rows = Sqlite.Rows(
    columns: ["raw_bytes", "type", "objectID", "note"],
    rows: [[Sqlite.Blob(raw), Sqlite.String("pull"), Sqlite.Null, Sqlite.Null]]
  )
  decoded_rows = rows.decode[Event]
  console.print("#{decoded_rows == Ok([Event(event_type: "pull", object_id: None, note: None, payload: raw)])}")
end
