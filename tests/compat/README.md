# Wire compatibility fixtures

These fixtures were written by Mo v0.9.0 at the source tree in commit `4209b774`. Keep the byte streams as release inputs.

| Fixture | Producer | Compatibility check |
| --- | --- | --- |
| `mobc_v04.bc` | `mo emit main.mo -o mobc_v04.bc` (pre-Phase-4 `*_raw` ABI) | Rejected cleanly by the bytecode verifier (`E1404`) after Phase 4 replaces `*_raw` hostops/prims with typed ABI. |
| `mosv_v01.bin` | v0.9.0 `mo_heap::saved::encode_value` with Decimal coefficient 17000000000000000001 | Decode with the current heap and re-encode to the same bytes. |
| `motr_v02.motrace` | `mo run --record motr_v02.motrace main.mo` | Replay the recorded host event and rewind without reading the original workspace. |
