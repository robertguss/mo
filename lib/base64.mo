module Base64
expose encode, encode_unpadded, decode, encode_url, decode_url

fn encode(bytes: Bytes) : Text
  promise "decode always recovers bytes encoded by encode"
    decode(result) == Some(bytes)
  end

  raw = encode_unpadded(bytes)
  "#{raw}#{"=".repeat(padding(raw))}"
end

fn encode_unpadded(bytes: Bytes) : Text
  promise "decode always recovers bytes encoded by encode_unpadded"
    decode(result) == Some(bytes)
  end

  bytes.to_base64url.replace("-", "+").replace("_", "/")
end

fn decode(text: Text) : Option(Bytes)
  return None if text.contains?("-") or text.contains?("_")
  decode_url(text.replace("+", "-").replace("/", "_"))
end

fn encode_url(bytes: Bytes) : Text
  promise "decode_url always recovers bytes encoded by encode_url"
    decode_url(result) == Some(bytes)
  end

  bytes.to_base64url
end

fn decode_url(text: Text) : Option(Bytes)
  raw = case text.split_once("=")
    None: text
    Some((data, suffix)):
      return None if padding(data) == 0 or suffix != "=".repeat(padding(data) - 1)
      data
  end
  decoded = try Bytes.from_base64url(raw)
  if decoded.to_base64url == raw: Some(decoded) else: None
end

fn padding(raw: Text) : Int
  (4 - raw.byte_count % 4) % 4
end

test "RFC 4648 vectors and canonical encodings"
  assert encode("".bytes) == ""
  assert encode("f".bytes) == "Zg=="
  assert encode("fo".bytes) == "Zm8="
  assert encode("foobar".bytes) == "Zm9vYmFy"
  assert encode_unpadded("f".bytes) == "Zg"
  assert decode("Zm9vYmFy") == Some("foobar".bytes)
  assert decode("Zg") == Some("f".bytes)
  assert decode("Zg=") == None
  assert decode("Zh==") == None
  assert decode("Zm9v\n") == None
  binary = Bytes.from_list([b'\xFB', b'\xFF'])
  assert encode(binary) == "+/8="
  assert encode_url(binary) == "-_8"
  assert decode_url("-_8=") == Some(binary)
  assert decode_url("+/8=") == None
  assert decode("-_8") == None
end
