import MoCore.Text.Basic

namespace MoCore.Text

-- Tables enumerate the nullary Lean constructors, not their Mo spellings.
def intOps : List (String × IntOp) :=
  [("add", .add), ("sub", .sub), ("mul", .mul), ("div", .div), ("rem", .rem),
   ("neg", .neg), ("abs", .abs), ("min", .min), ("max", .max), ("pow", .pow),
   ("floorDiv", .floorDiv), ("floorMod", .floorMod), ("checkedAdd", .checkedAdd),
   ("checkedSub", .checkedSub), ("checkedMul", .checkedMul), ("wrappingAdd", .wrappingAdd),
   ("wrappingSub", .wrappingSub), ("wrappingMul", .wrappingMul), ("saturatingAdd", .saturatingAdd),
   ("saturatingSub", .saturatingSub), ("saturatingMul", .saturatingMul), ("toText", .toText),
   ("toDecimal", .toDecimal), ("toBig", .toBig), ("toFloat", .toFloat), ("toChar", .toChar),
   ("toByte", .toByte), ("seconds", .seconds), ("milliseconds", .milliseconds), ("microseconds", .microseconds),
   ("minutes", .minutes), ("hours", .hours), ("days", .days),
   ("bitAnd", .bitAnd), ("bitOr", .bitOr), ("bitXor", .bitXor), ("bitNot", .bitNot),
   ("shl", .shl), ("shr", .shr), ("ushr", .ushr)]
def bigOps : List (String × BigOp) :=
  [("add", .add), ("sub", .sub), ("mul", .mul), ("div", .div), ("rem", .rem),
   ("neg", .neg), ("abs", .abs), ("min", .min), ("max", .max), ("pow", .pow),
   ("floorDiv", .floorDiv), ("floorMod", .floorMod), ("toInt", .toInt), ("toText", .toText)]
def byteOps : List (String × ByteOp) := [("toInt", .toInt), ("toText", .toText)]
def decOps : List (String × DecOp) :=
  [("add", .add), ("sub", .sub), ("mul", .mul), ("div", .div), ("rem", .rem), ("neg", .neg),
   ("abs", .abs), ("min", .min), ("max", .max), ("floor", .floor), ("ceil", .ceil),
   ("round", .round), ("toInt", .toInt), ("toText", .toText), ("toFixed", .toFixed), ("toFloat", .toFloat)]
def floatOps : List (String × FloatOp) :=
  [("add", .add), ("sub", .sub), ("mul", .mul), ("div", .div), ("rem", .rem), ("neg", .neg), ("abs", .abs),
   ("sqrt", .sqrt), ("floor", .floor), ("ceil", .ceil), ("round", .round),
   ("isNan", .isNan), ("isInfinite", .isInfinite), ("toDecimal", .toDecimal), ("toText", .toText),
   ("sin", .sin), ("cos", .cos), ("tan", .tan), ("asin", .asin), ("acos", .acos),
   ("atan2", .atan2), ("exp", .exp), ("ln", .ln), ("log10", .log10), ("pow", .pow),
   ("min", .min), ("max", .max), ("toInt", .toInt)]
def bases : List (String × Base) :=
  [("int", .int), ("bigInt", .bigInt), ("byte", .byte), ("decimal", .decimal),
   ("float", .float), ("bool", .bool), ("char", .char), ("text", .text),
   ("bytes", .bytes), ("time", .time), ("duration", .duration)]
def cmpOps : List (String × CmpOp) := [("lt", .lt), ("le", .le), ("gt", .gt), ("ge", .ge)]
def charOps : List (String × CharOp) :=
  [("code", .code), ("isDigit", .isDigit), ("isLetter", .isLetter), ("isWhiteSpace", .isWhiteSpace),
   ("lower", .lower), ("upper", .upper), ("toText", .toText), ("quoted", .quoted)]
def textOps : List (String × TextOp) :=
  [("concat", .concat), ("byteCount", .byteCount), ("charCount", .charCount), ("isEmpty", .isEmpty),
   ("chars", .chars), ("fromChars", .fromChars), ("lines", .lines), ("words", .words),
   ("split", .split), ("trim", .trim), ("trimStart", .trimStart), ("trimEnd", .trimEnd),
   ("startsWith", .startsWith), ("endsWith", .endsWith), ("contains", .contains),
   ("dropPrefix", .dropPrefix), ("dropSuffix", .dropSuffix), ("replace", .replace),
   ("repeat", .«repeat»), ("padLeft", .padLeft), ("padRight", .padRight), ("lower", .lower),
   ("upper", .upper), ("toInt", .toInt), ("toDecimal", .toDecimal), ("toFloat", .toFloat),
   ("join", .join), ("bytes", .bytes), ("quoted", .quoted),
   ("find", .find), ("rfind", .rfind), ("splitOnce", .splitOnce), ("rsplitOnce", .rsplitOnce),
   ("slice", .slice), ("toBig", .toBig)]
def bytesOps : List (String × BytesOp) :=
  [("size", .size), ("get", .get), ("decodeUtf8", .decodeUtf8), ("slice", .slice), ("join", .join),
   ("toHex", .toHex), ("fromHex", .fromHex), ("toBase64url", .toBase64url),
   ("fromBase64url", .fromBase64url), ("empty", .empty), ("zeroed", .zeroed),
   ("fromList", .fromList), ("toList", .toList), ("fromU16Be", .fromU16Be),
   ("fromU32Be", .fromU32Be), ("fromI64Be", .fromI64Be), ("u16BeAt", .u16BeAt),
   ("u32BeAt", .u32BeAt), ("i64BeAt", .i64BeAt), ("isEmpty", .isEmpty),
   ("compareSliceAt", .compareSliceAt), ("push", .push), ("concat", .concat), ("find", .find),
   ("fromU16Le", .fromU16Le), ("fromU32Le", .fromU32Le), ("fromI64Le", .fromI64Le),
   ("u16LeAt", .u16LeAt), ("u32LeAt", .u32LeAt), ("i64LeAt", .i64LeAt),
   ("fromF32Be", .fromF32Be), ("fromF32Le", .fromF32Le), ("fromF64Be", .fromF64Be),
   ("fromF64Le", .fromF64Le), ("f32BeAt", .f32BeAt), ("f32LeAt", .f32LeAt),
   ("f64BeAt", .f64BeAt), ("f64LeAt", .f64LeAt)]
def unicodeOps : List (String × UnicodeOp) :=
  [("graphemes", .graphemes), ("displayWidth", .displayWidth), ("normalizeNfc", .normalizeNfc),
   ("lowercase", .lowercase), ("uppercase", .uppercase), ("letter", .letter), ("digit", .digit)]
def cryptoOps : List (String × CryptoOp) :=
  [("sha256", .sha256), ("hmacSha256", .hmacSha256), ("constantTimeEq", .constantTimeEq),
   ("sealRaw", .sealRaw), ("openRaw", .openRaw), ("hashPasswordRaw", .hashPasswordRaw),
   ("verifyPassword", .verifyPassword), ("hmacSha1", .hmacSha1),
   ("verifySignatureRaw", .verifySignatureRaw), ("sha512", .sha512), ("hmacSha512", .hmacSha512), ("blake3", .blake3), ("ed25519PublicKeyRaw", .ed25519PublicKeyRaw), ("ed25519SignRaw", .ed25519SignRaw), ("p256PublicKeyRaw", .p256PublicKeyRaw), ("p256SignRaw", .p256SignRaw)]
def regexOps : List (String × RegexOp) :=
  [("validateRaw", .validateRaw), ("capturesRaw", .capturesRaw), ("replaceRaw", .replaceRaw), ("splitRaw", .splitRaw)]
def compressOps : List (String × CompressOp) :=
  [("gzipRaw", .gzipRaw), ("gunzipRaw", .gunzipRaw), ("deflateRaw", .deflateRaw), ("inflateRaw", .inflateRaw), ("zstdCompressRaw", .zstdCompressRaw), ("zstdDecompressRaw", .zstdDecompressRaw)]
def tzOps : List (String × TzOp) :=
  [("offsetRaw", .offsetRaw), ("resolveLocalRaw", .resolveLocalRaw)]
def jsonOps : List (String × JsonOp) :=
  [("quoteRaw", .quoteRaw), ("parseRaw", .parseRaw)]
def rangeOps : List (String × RangeOp) :=
  [("make", .make), ("start", .start), ("end", .«end»), ("toList", .toList),
   ("contains", .contains), ("toText", .toText)]
def timeOps : List (String × TimeOp) :=
  [("sub", .sub), ("add", .add), ("subDur", .subDur), ("checkedAdd", .checkedAdd),
   ("toText", .toText), ("parse", .parse), ("durAdd", .durAdd), ("durSub", .durSub),
   ("durMul", .durMul), ("durNeg", .durNeg), ("inMilliseconds", .inMilliseconds),
   ("inMicroseconds", .inMicroseconds), ("unixMicros", .unixMicros), ("fromUnixMicros", .fromUnixMicros),
   ("inSeconds", .inSeconds), ("durToText", .durToText)]
def setOps : List (String × SetOp) :=
  [("empty", .empty), ("size", .size), ("isEmpty", .isEmpty), ("has", .has), ("add", .add),
   ("remove", .remove), ("union", .union), ("intersection", .intersection),
   ("difference", .difference), ("toList", .toList), ("ofList", .ofList)]
def mapOps : List (String × MapOp) :=
  [("empty", .empty), ("size", .size), ("isEmpty", .isEmpty), ("get", .get), ("has", .has),
   ("set", .set), ("remove", .remove), ("keys", .keys), ("values", .values), ("entries", .entries),
   ("ofList", .ofList), ("take", .take)]

def listOut : ListOp → Sexp
  | .lit n => tag "lit" [natural n]
  | .zip t => tag "zip" [tyOut t]
  | .size => tag "size" | .isEmpty => tag "isEmpty" | .get => tag "get"
  | .first => tag "first" | .last => tag "last" | .append => tag "append"
  | .prepend => tag "prepend" | .concat => tag "concat" | .reverse => tag "reverse"
  | .take => tag "take" | .drop => tag "drop" | .set => tag "set"
  | .removeAt => tag "removeAt" | .uncons => tag "uncons" | .enumerate => tag "enumerate"
  | .contains => tag "contains" | .unique => tag "unique"
def listIn : Sexp → Parse ListOp
  | .node [.atom "lit", n] => return .lit (← asNat n)
  | .node [.atom "zip", t] => return .zip (← tyIn t)
  | .node [.atom "size"] => pure .size | .node [.atom "isEmpty"] => pure .isEmpty
  | .node [.atom "get"] => pure .get | .node [.atom "first"] => pure .first
  | .node [.atom "last"] => pure .last | .node [.atom "append"] => pure .append
  | .node [.atom "prepend"] => pure .prepend | .node [.atom "concat"] => pure .concat
  | .node [.atom "reverse"] => pure .reverse | .node [.atom "take"] => pure .take
  | .node [.atom "drop"] => pure .drop | .node [.atom "set"] => pure .set
  | .node [.atom "removeAt"] => pure .removeAt | .node [.atom "uncons"] => pure .uncons
  | .node [.atom "enumerate"] => pure .enumerate | .node [.atom "contains"] => pure .contains
  | .node [.atom "unique"] => pure .unique
  | _ => throw "invalid ListOp"
def mapOut : MapOp → Sexp
  | .lit n => tag "lit" [natural n]
  | o => enumOut mapOps o
def mapIn : Sexp → Parse MapOp
  | .node [.atom "lit", n] => return .lit (← asNat n)
  | s => enumIn mapOps s
def ioOps : List (String × IoOp) :=
  [("argsList", .argsList), ("envGet", .envGet), ("print", .print), ("printError", .printError),
   ("readLine", .readLine), ("printed", .printed), ("printedErrors", .printedErrors),
   ("writeText", .writeText), ("appendText", .appendText), ("remove", .remove),
   ("makeFolder", .makeFolder),
   ("readOnly", .readOnly), ("now", .now), ("sleep", .sleep), ("randomInt", .randomInt),
   ("consoleFake", .consoleFake), ("consoleFakeInput", .consoleFakeInput),
   ("filesInMemory", .filesInMemory), ("filesCrash", .filesCrash), ("clockFixed", .clockFixed),
   ("clockWithJitter", .clockWithJitter),
   ("envToMap", .envToMap),
   ("consoleWrite", .consoleWrite),
   ("consoleWriteError", .consoleWriteError),
   ("consoleFlush", .consoleFlush),
   ("consoleReadBytes", .consoleReadBytes),
   ("consoleWriteBytes", .consoleWriteBytes),
   ("consoleIsatty", .consoleIsatty),
   ("consoleFakeBytes", .consoleFakeBytes),
   ("consoleWrittenBytes", .consoleWrittenBytes),
   ("connectionSetTimeouts", .connectionSetTimeouts),
   ("connectionRecycle", .connectionRecycle),
   ("networkConnectUnix", .networkConnectUnix),
   ("connectionWebsocketKeyRaw", .connectionWebsocketKeyRaw),
   ("connectionWebsocketFrameRaw", .connectionWebsocketFrameRaw),
   ("connectionWebsocketStepRaw", .connectionWebsocketStepRaw),
   ("commandWithEnv", .commandWithEnv),
   ("commandAllowWorkspacePathsRaw", .commandAllowWorkspacePathsRaw),
   ("commandAllowReadPathRaw", .commandAllowReadPathRaw),
   ("commandRunStdinRaw", .commandRunStdinRaw),
   ("commandSpawnStdinRaw", .commandSpawnStdinRaw),
   ("commandProcessWriteStdinRaw", .commandProcessWriteStdinRaw),
   ("processesMaxChildren", .processesMaxChildren), ("processesDemonitor", .processesDemonitor), ("processesLink", .processesLink), ("processesUnlink", .processesUnlink), ("processesStop", .processesStop), ("processesSelfId", .processesSelfId), ("processesAlive", .processesAlive), ("processesSimulated", .processesSimulated),
   ("httpServerAllowBind", .httpServerAllowBind), ("httpServerListen", .httpServerListen),
   ("httpServerFake", .httpServerFake), ("httpServerFakeOpen", .httpServerFakeOpen),
   ("httpServerFakeWs", .httpServerFakeWs), ("httpListenerPort", .httpListenerPort),
   ("httpListenerAcceptSpawn", .httpListenerAcceptSpawn), ("httpListenerClose", .httpListenerClose),
   ("httpExchangeRequest", .httpExchangeRequest), ("httpExchangeBodyReader", .httpExchangeBodyReader),
   ("httpExchangeRespond", .httpExchangeRespond), ("httpExchangeStartStream", .httpExchangeStartStream),
   ("httpExchangeStartSse", .httpExchangeStartSse), ("httpExchangeUpgradeWs", .httpExchangeUpgradeWs),
   ("httpBodyReaderNext", .httpBodyReaderNext), ("httpBodyWriterWrite", .httpBodyWriterWrite),
   ("httpBodyWriterFinish", .httpBodyWriterFinish), ("httpSseSend", .httpSseSend),
   ("httpSsePing", .httpSsePing), ("httpSseClose", .httpSseClose),
   ("httpWsReceive", .httpWsReceive), ("httpWsSendText", .httpWsSendText),
   ("httpWsSendBytes", .httpWsSendBytes), ("httpWsPing", .httpWsPing),
   ("httpWsClose", .httpWsClose),
   ("commandProcessCloseStdinRaw", .commandProcessCloseStdinRaw),
   ("clockMonotonic", .clockMonotonic),
   ("filesInMemoryBytes", .filesInMemoryBytes),
   ("filesStatRaw", .filesStatRaw),
   ("readFilesStatRaw", .readFilesStatRaw),
   ("filesRemoveFolder", .filesRemoveFolder),
   ("filesRemoveAll", .filesRemoveAll),
   ("filesTempFolder", .filesTempFolder),
   ("randomSeeded", .randomSeeded), ("argsOf", .argsOf), ("envOf", .envOf),
   ("connect", .connect), ("connectSecure", .connectSecure), ("send", .send), ("receive", .receive),
   ("networkFake", .networkFake), ("networkWithChaos", .networkWithChaos), ("allowHosts", .allowHosts),
   ("networkAuthorizeRelayRaw", .networkAuthorizeRelayRaw), ("sqliteOpen", .sqliteOpen),
   ("sqliteFake", .sqliteFake), ("sqliteWithChaos", .sqliteWithChaos), ("sqliteRun", .sqliteRun), ("sqliteQuery", .sqliteQuery),
   ("sqliteExecuteRaw", .sqliteExecuteRaw), ("sqliteExecBatch", .sqliteExecBatch),
   ("commandRunRaw", .commandRunRaw), ("commandWithin", .commandWithin),
   ("commandAllowPrograms", .commandAllowPrograms), ("commandFake", .commandFake),
   ("secureRandomBytes", .secureRandomBytes), ("secureRandomSeeded", .secureRandomSeeded),
   ("writeBytes", .writeBytes), ("rename", .rename), ("fileOpen", .fileOpen),
   ("fileReadAt", .fileReadAt), ("fileWriteAt", .fileWriteAt), ("fileSize", .fileSize),
   ("fileTruncate", .fileTruncate), ("fileSync", .fileSync),
   ("fileLockShared", .fileLockShared), ("fileLockExclusive", .fileLockExclusive),
   ("fileUnlock", .fileUnlock), ("readFileOpen", .readFileOpen),
   ("networkFakeScripted", .networkFakeScripted), ("networkRecordedCalls", .networkRecordedCalls),
   ("sqliteStatsRaw", .sqliteStatsRaw), ("sqliteResetStatsRaw", .sqliteResetStatsRaw),
   ("commandAllowLoopback", .commandAllowLoopback), ("commandSpawnRaw", .commandSpawnRaw),
   ("commandProcessPid", .commandProcessPid), ("commandProcessAlive", .commandProcessAlive),
   ("commandProcessKillRaw", .commandProcessKillRaw), ("commandProcessWaitRaw", .commandProcessWaitRaw),
   ("commandProcessPollRaw", .commandProcessPollRaw)]
def ioOut : IoOp → Sexp
  | .processesSpawn t => tag "processesSpawn" [tyOut t]
  | .processesSpawnLinked t => tag "processesSpawnLinked" [tyOut t]
  | .processesOpenMailbox t => tag "processesOpenMailbox" [tyOut t]
  | .processesMonitor t => tag "processesMonitor" [tyOut t]
  | .pidSend t => tag "pidSend" [tyOut t]
  | .pidSendWait t => tag "pidSendWait" [tyOut t]
  | .pidAlive t => tag "pidAlive" [tyOut t]
  | .pidId t => tag "pidId" [tyOut t]
  | .mailboxReceive t => tag "mailboxReceive" [tyOut t]
  | .mailboxReceiveSignal t => tag "mailboxReceiveSignal" [tyOut t]
  | .mailboxTrapExits t => tag "mailboxTrapExits" [tyOut t]
  | .mailboxLen t => tag "mailboxLen" [tyOut t]
  | .mailboxClose t => tag "mailboxClose" [tyOut t]
  | .readText ro => tag "readText" [boolean ro]
  | .readBytes ro => tag "readBytes" [boolean ro]
  | .list ro => tag "list" [boolean ro]
  | .entries ro => tag "entries" [boolean ro]
  | .«exists» ro => tag "exists" [boolean ro]
  | .within ro => tag "within" [boolean ro]
  | o => enumOut ioOps o
def ioIn : Sexp → Parse IoOp
  | .node [.atom "processesSpawn", t] => return .processesSpawn (← tyIn t)
  | .node [.atom "processesSpawnLinked", t] => return .processesSpawnLinked (← tyIn t)
  | .node [.atom "processesOpenMailbox", t] => return .processesOpenMailbox (← tyIn t)
  | .node [.atom "processesMonitor", t] => return .processesMonitor (← tyIn t)
  | .node [.atom "pidSend", t] => return .pidSend (← tyIn t)
  | .node [.atom "pidSendWait", t] => return .pidSendWait (← tyIn t)
  | .node [.atom "pidAlive", t] => return .pidAlive (← tyIn t)
  | .node [.atom "pidId", t] => return .pidId (← tyIn t)
  | .node [.atom "mailboxReceive", t] => return .mailboxReceive (← tyIn t)
  | .node [.atom "mailboxReceiveSignal", t] => return .mailboxReceiveSignal (← tyIn t)
  | .node [.atom "mailboxTrapExits", t] => return .mailboxTrapExits (← tyIn t)
  | .node [.atom "mailboxLen", t] => return .mailboxLen (← tyIn t)
  | .node [.atom "mailboxClose", t] => return .mailboxClose (← tyIn t)
  | .node [.atom "readText", ro] => return .readText (← asBool ro)
  | .node [.atom "readBytes", ro] => return .readBytes (← asBool ro)
  | .node [.atom "list", ro] => return .list (← asBool ro)
  | .node [.atom "entries", ro] => return .entries (← asBool ro)
  | .node [.atom "exists", ro] => return .«exists» (← asBool ro)
  | .node [.atom "within", ro] => return .within (← asBool ro)
  | s => enumIn ioOps s

def simOut : SimOp → Sexp
  | .start d => tag "start" [natural d]
  | .send d t args result => tag "send" [natural d, natural t, seq (args.map tyOut), tyOut result]
  | .advance => tag "advance"
  | .crash => tag "crash"
  | .restart => tag "restart"

def simIn : Sexp → Parse SimOp
  | .node [.atom "start", d] => return .start (← asNat d)
  | .node [.atom "send", d, t, args, result] =>
    return .send (← asNat d) (← asNat t) (← asList tyIn args) (← tyIn result)
  | .node [.atom "advance"] => pure .advance
  | .node [.atom "crash"] => pure .crash
  | .node [.atom "restart"] => pure .restart
  | _ => throw "invalid SimOp"

def primOut : Prim → Sexp
  | .int o => tag "int" [enumOut intOps o]
  | .big o => tag "big" [enumOut bigOps o]
  | .byte o => tag "byte" [enumOut byteOps o]
  | .dec o => tag "dec" [enumOut decOps o]
  | .float o => tag "float" [enumOut floatOps o]
  | .not => tag "not"
  | .cmp b o => tag "cmp" [enumOut bases b, enumOut cmpOps o]
  | .char o => tag "char" [enumOut charOps o]
  | .text o => tag "text" [enumOut textOps o]
  | .bytes o => tag "bytes" [enumOut bytesOps o]
  | .unicode16 o => tag "unicode16" [enumOut unicodeOps o]
  | .crypto o => tag "crypto" [enumOut cryptoOps o]
  | .tz o => tag "tz" [enumOut tzOps o]
  | .compress o => tag "compress" [enumOut compressOps o]
  | .regex o => tag "regex" [enumOut regexOps o]
  | .json o => tag "json" [enumOut jsonOps o]
  | .sim o => tag "sim" [simOut o]
  | .range o => tag "range" [enumOut rangeOps o]
  | .time o => tag "time" [enumOut timeOps o]
  | .list t o => tag "list" [tyOut t, listOut o]
  | .map k v o => tag "map" [tyOut k, tyOut v, mapOut o]
  | .set t o => tag "set" [tyOut t, enumOut setOps o]
  | .eq t => tag "eq" [tyOut t]
  | .structural t => tag "structural" [tyOut t]
  | .io o => tag "io" [ioOut o]
def primIn : Sexp → Parse Prim
  | .node [.atom "int", o] => return .int (← enumIn intOps o)
  | .node [.atom "big", o] => return .big (← enumIn bigOps o)
  | .node [.atom "byte", o] => return .byte (← enumIn byteOps o)
  | .node [.atom "dec", o] => return .dec (← enumIn decOps o)
  | .node [.atom "float", o] => return .float (← enumIn floatOps o)
  | .node [.atom "not"] => pure .not
  | .node [.atom "cmp", b, o] => return .cmp (← enumIn bases b) (← enumIn cmpOps o)
  | .node [.atom "char", o] => return .char (← enumIn charOps o)
  | .node [.atom "text", o] => return .text (← enumIn textOps o)
  | .node [.atom "bytes", o] => return .bytes (← enumIn bytesOps o)
  | .node [.atom "unicode16", o] => return .unicode16 (← enumIn unicodeOps o)
  | .node [.atom "crypto", o] => return .crypto (← enumIn cryptoOps o)
  | .node [.atom "tz", o] => return .tz (← enumIn tzOps o)
  | .node [.atom "compress", o] => return .compress (← enumIn compressOps o)
  | .node [.atom "regex", o] => return .regex (← enumIn regexOps o)
  | .node [.atom "json", o] => return .json (← enumIn jsonOps o)
  | .node [.atom "sim", o] => return .sim (← simIn o)
  | .node [.atom "range", o] => return .range (← enumIn rangeOps o)
  | .node [.atom "time", o] => return .time (← enumIn timeOps o)
  | .node [.atom "list", t, o] => return .list (← tyIn t) (← listIn o)
  | .node [.atom "map", k, v, o] => return .map (← tyIn k) (← tyIn v) (← mapIn o)
  | .node [.atom "set", t, o] => return .set (← tyIn t) (← enumIn setOps o)
  | .node [.atom "eq", t] => return .eq (← tyIn t)
  | .node [.atom "structural", t] => return .structural (← tyIn t)
  | .node [.atom "io", o] => return .io (← ioIn o)
  | _ => throw "invalid primitive constructor or arity"

end MoCore.Text
