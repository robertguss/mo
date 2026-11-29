## Unicode 16.0 operations of reference section 14. The C primitives own the algorithms;
## these tests pin their results through the Mo module.
module Unicode16

test "letter follows Unicode general category L, not Alphabetic"
  for c in "Azéǅʰ界\u{10400}\u{1C89}\u{AC00}\u{D7A3}".chars
    assert Unicode16.letter?(c)
    assert not Unicode16.digit?(c)
  end
  for c in "09٠９\u{1D7CE}\u{10D40}".chars
    assert Unicode16.digit?(c)
    assert not Unicode16.letter?(c)
  end
end

test "classification excludes marks, other numbers and unassigned code points"
  for c in "\u{0} @[_`{²Ⅳ\u{301}\u{345}\u{903}\u{378}\u{E000}\u{1F600}\u{10FFFF}".chars
    assert not Unicode16.letter?(c)
    assert not Unicode16.digit?(c)
  end
end

test "graphemes splits user-perceived characters without normalizing their bytes"
  assert Unicode16.graphemes("") == []
  assert Unicode16.graphemes("aé!") == ["a", "é", "!"]
  assert Unicode16.graphemes("e\u{301}x") == ["e\u{301}", "x"]
  assert Unicode16.graphemes("a\r\nb") == ["a", "\r\n", "b"]
  assert Unicode16.graphemes("👍🏽👩\u{200D}💻🇨🇦🇺") == ["👍🏽", "👩\u{200D}💻", "🇨🇦", "🇺"]
  assert Unicode16.graphemes("\u{1100}\u{1161}\u{11A8}") == ["\u{1100}\u{1161}\u{11A8}"]
  assert Unicode16.graphemes("क्ष") == ["क्ष"]
end

test "display_width counts columns per grapheme rather than bytes or scalars"
  assert Unicode16.display_width("") == 0
  assert Unicode16.display_width("abc") == 3
  assert Unicode16.display_width("é") == 1
  assert Unicode16.display_width("e\u{301}") == 1
  assert Unicode16.display_width("界Ａ") == 4
  assert Unicode16.display_width("·") == 1
  assert Unicode16.display_width("का") == 1
  assert Unicode16.display_width("क्ष") == 1
  assert Unicode16.display_width("\u{1100}\u{1161}\u{11A8}") == 2
  assert Unicode16.display_width("a\tb\r\nc") == 3
  assert Unicode16.display_width("\u{0}\u{1F}\u{7F}\u{85}\u{301}\u{903}\u{20DD}\u{200D}") == 0
end

test "display_width counts emoji sequences as two columns and lone flag letters as one"
  assert Unicode16.display_width("😀") == 2
  assert Unicode16.display_width("❤") == 1
  assert Unicode16.display_width("❤️") == 2
  assert Unicode16.display_width("👍🏽") == 2
  assert Unicode16.display_width("👩\u{200D}💻") == 2
  assert Unicode16.display_width("1\u{FE0F}\u{20E3}") == 2
  assert Unicode16.display_width("🇨🇦") == 2
  assert Unicode16.display_width("🇨") == 1
  assert Unicode16.display_width("🇨🇦🇺") == 3
  assert Unicode16.display_width("a👩\u{200D}💻界e\u{301}") == 6
end

test "normalize_nfc composes canonical equivalents but not compatibility characters"
  assert Unicode16.normalize_nfc("") == ""
  assert Unicode16.normalize_nfc("plain text") == "plain text"
  assert Unicode16.normalize_nfc("e\u{301}") == "é"
  assert Unicode16.normalize_nfc("é") == "é"
  assert Unicode16.normalize_nfc("a\u{315}\u{300}") == "à\u{315}"
  assert Unicode16.normalize_nfc("\u{1100}\u{1161}\u{11A8}") == "각"
  assert Unicode16.normalize_nfc("ﬁ①") == "ﬁ①"
end

test "lowercase uses full Unicode mappings without locale tailoring or normalization"
  assert Unicode16.lowercase("") == ""
  assert Unicode16.lowercase("Ça") == "ça"
  assert Unicode16.lowercase("ÉCOLE, 123!") == "école, 123!"
  assert Unicode16.lowercase("Iİ") == "ii\u{307}"
  assert Unicode16.lowercase("E\u{301}") == "e\u{301}"
  assert Unicode16.lowercase("\u{10400}") == "\u{10428}"
end

test "lowercase chooses final sigma from the original cased context"
  assert Unicode16.lowercase("Σ") == "σ"
  assert Unicode16.lowercase("ΟΣ") == "ος"
  assert Unicode16.lowercase("ΟΣΑ") == "οσα"
  assert Unicode16.lowercase("Α\u{301}Σ\u{301}") == "α\u{301}ς\u{301}"
  assert Unicode16.lowercase("ΑΣ\u{301}Α") == "ασ\u{301}α"
  assert Unicode16.lowercase("ʰΣ") == "ʰσ"
end

test "uppercase uses full Unicode mappings without locale tailoring or normalization"
  assert Unicode16.uppercase("") == ""
  assert Unicode16.uppercase("Ça") == "ÇA"
  assert Unicode16.uppercase("Straße, 123!") == "STRASSE, 123!"
  assert Unicode16.uppercase("ﬁ") == "FI"
  assert Unicode16.uppercase("iı") == "II"
  assert Unicode16.uppercase("σς") == "ΣΣ"
  assert Unicode16.uppercase("e\u{301}") == "E\u{301}"
  assert Unicode16.uppercase("\u{10428}") == "\u{10400}"
end

test "normalize_nfd, nonspacing_mark?, strip_marks and words handle Greek, Hebrew and accents"
  assert Unicode16.normalize_nfd("é") == "e\u{301}"
  assert Unicode16.normalize_nfd("plain") == "plain"
  assert Unicode16.nonspacing_mark?('\u{301}')
  assert Unicode16.nonspacing_mark?('\u{345}')
  assert Unicode16.nonspacing_mark?('\u{5B0}')
  assert not Unicode16.nonspacing_mark?('a')
  assert not Unicode16.nonspacing_mark?('־')

  assert Unicode16.strip_marks("Café “Résumé”") == "Cafe “Resume”"
  assert Unicode16.strip_marks("ἀγάπῃ δικαιοσύνη πίστις") == "αγαπη δικαιοσυνη πιστις"
  assert Unicode16.strip_marks("יְהוָה חֶסֶד בְּרִית") == "יהוה חסד ברית"
  assert Unicode16.strip_marks("\u{1100}\u{1161}\u{11A8}") == "각"

  assert Unicode16.words("Hello, Arvo_v2!") == ["Hello", "Arvo", "v2"]
  assert Unicode16.words(Unicode16.strip_marks("כָּל־הָאָרֶץ׃ ἀγάπη·πίστις")) == [
    "כל",
    "הארץ",
    "αγαπη",
    "πιστις"
  ]
  assert Unicode16.words("   ... --- ") == []
end

test "batch FTS chunk packing, KV stream sorting, and partition merging round-trip"
  packed_res = Unicode16.fts_pack_chunk(
    ["Grace & Peace", "Ἀγάπη πίστις λόγος", ""],
    [0, 1, 0],
    [3, 1, 1],
    [2, 1],
    [0, 1],
    1,
    64,
    true
  )
  assert packed_res is Ok((dtoks, dwlens, dterms, parts))
  assert dtoks == [5, 0]
  assert dwlens == [9, 0]
  assert dterms.size == 2
  assert parts.size == 128

  combined = Bytes.join(parts)
  assert Bytes.fts_merge_partition(combined, 9.0.to_float, 1.2.to_float, 0.75.to_float, true) is
    Ok((tk, tv, bk, bv, pv))
  assert tk == ["grace".bytes, "peace".bytes, "αγαπη".bytes, "λογοσ".bytes, "πιστισ".bytes]
  assert tv.size == 5
  assert bk.size == 5
  assert bv.size == 5
  assert pv.size == 5

  tdir0 = tv.get(0) or stop "tdir 0"
  assert Bytes.fts_plan_blocks(
    tdir0,
    1.0.to_float,
    9.0.to_float,
    1.2.to_float,
    0.75.to_float,
    true,
    0
  ) is Ok((1, mds, mws, ubs, sblks))
  assert mds == [1]
  assert mws.size == 1
  assert ubs.size == 1
  assert sblks == [0]

  blk0 = bv.get(0) or stop "blk 0"
  assert Bytes.fts_score_block(blk0, 1.0.to_float, 9.0.to_float, 1.2.to_float, 0.75.to_float, 0, 0.0.to_float) is
    Ok((dids, scs, fms, sids))
  assert dids == [1]
  assert scs.size == 1
  assert fms == [1]
  assert sids == [0]

  pos0 = pv.get(0) or stop "pos 0"
  assert Bytes.fts_phrase_match([pos0], [0]) == Ok(true)

  packed_pages = Bytes.pack_slotted_leaves(
    ["a".bytes, "b".bytes],
    ["hello".bytes, Bytes.zeroed(2500)],
    2,
    3845,
    6
  )
  assert packed_pages is Ok((pchunks, lkeys, lpids, next_pid))
  assert pchunks.size == 1
  assert lkeys == ["a".bytes]
  assert lpids.size == 1
  assert next_pid == 3

  kv_raw = Bytes.join([
    Bytes.from_u32_be(1),
    "b".bytes,
    Bytes.from_u32_be(1),
    "2".bytes,
    Bytes.from_u32_be(1),
    "a".bytes,
    Bytes.from_u32_be(1),
    "1".bytes
  ])
  assert Bytes.sort_kv_stream(kv_raw, true) == Ok((["a".bytes, "b".bytes], ["1".bytes, "2".bytes]))
  dup_raw = Bytes.join([
    Bytes.from_u32_be(1),
    "a".bytes,
    Bytes.from_u32_be(1),
    "1".bytes,
    Bytes.from_u32_be(1),
    "a".bytes,
    Bytes.from_u32_be(1),
    "2".bytes
  ])
  assert Bytes.sort_kv_stream(dup_raw, true) is Error(_)
  assert Bytes.sort_kv_stream(dup_raw, false) == Ok((["a".bytes], ["2".bytes]))
end
