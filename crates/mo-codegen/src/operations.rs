use mo_core::{IoOp, ListOp, MapOp, Prim};
use mo_def::core_ops::{
    CoreBase, CoreCmpOp, CoreDecOp, CoreFloatOp, CoreIntOp, CoreListNullaryOp, CoreRangeOp,
    CoreTimeOp,
};
use mo_def::{HostOpId, Opcode, PrimId, SigAbility, SigDesc, SigType};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Expansion {
    #[default]
    None,
    RangeToText,
    ListUncons,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiteralOp {
    #[default]
    None,
    List,
    Map,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    pub opcode: Option<Opcode>,
    pub row: u32,
    pub sig: &'static SigDesc,
    pub params: &'static str,
    pub expansion: Expansion,
    pub literal: LiteralOp,
    pub compare: bool,
    pub reverse: bool,
}

impl Default for Operation {
    fn default() -> Self {
        Self {
            opcode: None,
            row: 0,
            sig: &SigDesc::EMPTY,
            params: "",
            expansion: Expansion::None,
            literal: LiteralOp::None,
            compare: false,
            reverse: false,
        }
    }
}

const SIG_INT_BIN: SigDesc = SigDesc {
    params: &[SigType::Int, SigType::Int],
    ret: SigType::Int,
    constraint: None,
};
const SIG_INT_UN: SigDesc = SigDesc {
    params: &[SigType::Int],
    ret: SigType::Int,
    constraint: None,
};
const SIG_DEC_BIN: SigDesc = SigDesc {
    params: &[SigType::Decimal, SigType::Decimal],
    ret: SigType::Decimal,
    constraint: None,
};
const SIG_DEC_UN: SigDesc = SigDesc {
    params: &[SigType::Decimal],
    ret: SigType::Decimal,
    constraint: None,
};
const SIG_FLOAT_BIN: SigDesc = SigDesc {
    params: &[SigType::Float, SigType::Float],
    ret: SigType::Float,
    constraint: None,
};
const SIG_FLOAT_UN: SigDesc = SigDesc {
    params: &[SigType::Float],
    ret: SigType::Float,
    constraint: None,
};
const SIG_BOOL_UN: SigDesc = SigDesc {
    params: &[SigType::Bool],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_INT: SigDesc = SigDesc {
    params: &[SigType::Int, SigType::Int],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_BYTE: SigDesc = SigDesc {
    params: &[SigType::Byte, SigType::Byte],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_DEC: SigDesc = SigDesc {
    params: &[SigType::Decimal, SigType::Decimal],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_FLOAT: SigDesc = SigDesc {
    params: &[SigType::Float, SigType::Float],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_BOOL: SigDesc = SigDesc {
    params: &[SigType::Bool, SigType::Bool],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_CHAR: SigDesc = SigDesc {
    params: &[SigType::Char, SigType::Char],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_TIME: SigDesc = SigDesc {
    params: &[SigType::Time, SigType::Time],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_CMP_DUR: SigDesc = SigDesc {
    params: &[SigType::Duration, SigType::Duration],
    ret: SigType::Bool,
    constraint: None,
};
const SIG_MAKE_RANGE: SigDesc = SigDesc {
    params: &[SigType::Int, SigType::Int],
    ret: SigType::Range,
    constraint: None,
};
const SIG_RANGE_BOUND: SigDesc = SigDesc {
    params: &[SigType::Range],
    ret: SigType::Int,
    constraint: None,
};
const SIG_RANGE_TO_TEXT: SigDesc = SigDesc {
    params: &[SigType::Range],
    ret: SigType::Text,
    constraint: None,
};
const SIG_DIFF_TIME: SigDesc = SigDesc {
    params: &[SigType::Time, SigType::Time],
    ret: SigType::Duration,
    constraint: None,
};
const SIG_SHIFT_TIME: SigDesc = SigDesc {
    params: &[SigType::Time, SigType::Duration],
    ret: SigType::Time,
    constraint: None,
};
const SIG_DUR_BIN: SigDesc = SigDesc {
    params: &[SigType::Duration, SigType::Duration],
    ret: SigType::Duration,
    constraint: None,
};
const SIG_DUR_SCALE: SigDesc = SigDesc {
    params: &[SigType::Duration, SigType::Int],
    ret: SigType::Duration,
    constraint: None,
};
const SIG_DUR_UN: SigDesc = SigDesc {
    params: &[SigType::Duration],
    ret: SigType::Duration,
    constraint: None,
};
const SIG_LIST_UNCONS: SigDesc = SigDesc {
    params: &[SigType::List(&SigType::Param(0))],
    ret: SigType::Option(&SigType::Tuple(&[
        SigType::Param(0),
        SigType::List(&SigType::Param(0)),
    ])),
    constraint: None,
};
const SIG_EQUAL: SigDesc = SigDesc {
    params: &[SigType::Param(0), SigType::Param(0)],
    ret: SigType::Bool,
    constraint: Some((0, SigAbility::Equal)),
};

#[must_use]
pub const fn primitive_op(id: PrimId) -> Operation {
    let info = id.info();
    Operation {
        opcode: Some(Opcode::Prim),
        row: id as u32,
        sig: &info.sig,
        params: info.params,
        expansion: Expansion::None,
        literal: LiteralOp::None,
        compare: false,
        reverse: false,
    }
}

#[must_use]
pub const fn host_op(id: HostOpId) -> Operation {
    let info = id.info();
    Operation {
        opcode: Some(Opcode::Host),
        row: id as u32,
        sig: &info.sig,
        params: info.params,
        expansion: Expansion::None,
        literal: LiteralOp::None,
        compare: false,
        reverse: false,
    }
}

const fn native(opcode: Opcode, sig: &'static SigDesc, params: &'static str) -> Operation {
    Operation {
        opcode: Some(opcode),
        row: 0,
        sig,
        params,
        expansion: Expansion::None,
        literal: LiteralOp::None,
        compare: false,
        reverse: false,
    }
}

fn comparison(base: CoreBase, cmp_op: CoreCmpOp) -> Operation {
    let inclusive = matches!(cmp_op, CoreCmpOp::Le | CoreCmpOp::Ge);
    let reverse = matches!(cmp_op, CoreCmpOp::Gt | CoreCmpOp::Ge);
    let mut out = match base {
        CoreBase::BigInt => {
            let mut op = primitive_op(PrimId::BigintCompare);
            op.compare = true;
            op
        }
        CoreBase::Text => {
            let mut op = primitive_op(PrimId::TextCompare);
            op.compare = true;
            op
        }
        CoreBase::Bytes => {
            let mut op = primitive_op(PrimId::BytesCompare);
            op.compare = true;
            op
        }
        CoreBase::Int => native(
            if inclusive {
                Opcode::LeInt
            } else {
                Opcode::LtInt
            },
            &SIG_CMP_INT,
            "bb",
        ),
        CoreBase::Byte => native(
            if inclusive {
                Opcode::LeByte
            } else {
                Opcode::LtByte
            },
            &SIG_CMP_BYTE,
            "bb",
        ),
        CoreBase::Decimal => native(
            if inclusive {
                Opcode::LeDecimal
            } else {
                Opcode::LtDecimal
            },
            &SIG_CMP_DEC,
            "bb",
        ),
        CoreBase::Float => native(
            if inclusive {
                Opcode::LeFloat
            } else {
                Opcode::LtFloat
            },
            &SIG_CMP_FLOAT,
            "bb",
        ),
        CoreBase::Bool => native(
            if inclusive {
                Opcode::LeBool
            } else {
                Opcode::LtBool
            },
            &SIG_CMP_BOOL,
            "bb",
        ),
        CoreBase::Char => native(
            if inclusive {
                Opcode::LeChar
            } else {
                Opcode::LtChar
            },
            &SIG_CMP_CHAR,
            "bb",
        ),
        CoreBase::Time => native(
            if inclusive {
                Opcode::LeTime
            } else {
                Opcode::LtTime
            },
            &SIG_CMP_TIME,
            "bb",
        ),
        CoreBase::Duration => native(
            if inclusive {
                Opcode::LeDuration
            } else {
                Opcode::LtDuration
            },
            &SIG_CMP_DUR,
            "bb",
        ),
    };
    out.reverse = reverse;
    out
}

#[must_use]
pub fn resolve_operation(prim: &Prim) -> Option<Operation> {
    let id = match prim {
        Prim::Sim(_) => return None,
        Prim::Int(op) => match op.prim_id() {
            Some(id) => id,
            None => {
                return Some(match op {
                    CoreIntOp::Add => native(Opcode::AddInt, &SIG_INT_BIN, "bb"),
                    CoreIntOp::Sub => native(Opcode::SubInt, &SIG_INT_BIN, "bb"),
                    CoreIntOp::Mul => native(Opcode::MulInt, &SIG_INT_BIN, "bb"),
                    CoreIntOp::Div => native(Opcode::DivInt, &SIG_INT_BIN, "bb"),
                    CoreIntOp::Rem => native(Opcode::RemInt, &SIG_INT_BIN, "bb"),
                    CoreIntOp::Neg => native(Opcode::NegInt, &SIG_INT_UN, "b"),
                    _ => return None,
                });
            }
        },
        Prim::Big(op) => op.prim_id(),
        Prim::Byte(op) => op.prim_id(),
        Prim::Dec(op) => match op.prim_id() {
            Some(id) => id,
            None => {
                return Some(match op {
                    CoreDecOp::Add => native(Opcode::AddDecimal, &SIG_DEC_BIN, "bb"),
                    CoreDecOp::Sub => native(Opcode::SubDecimal, &SIG_DEC_BIN, "bb"),
                    CoreDecOp::Mul => native(Opcode::MulDecimal, &SIG_DEC_BIN, "bb"),
                    CoreDecOp::Div => native(Opcode::DivDecimal, &SIG_DEC_BIN, "bb"),
                    CoreDecOp::Rem => native(Opcode::RemDecimal, &SIG_DEC_BIN, "bb"),
                    CoreDecOp::Neg => native(Opcode::NegDecimal, &SIG_DEC_UN, "b"),
                    _ => return None,
                });
            }
        },
        Prim::Float(op) => match op.prim_id() {
            Some(id) => id,
            None => {
                return Some(match op {
                    CoreFloatOp::Add => native(Opcode::AddFloat, &SIG_FLOAT_BIN, "bb"),
                    CoreFloatOp::Sub => native(Opcode::SubFloat, &SIG_FLOAT_BIN, "bb"),
                    CoreFloatOp::Mul => native(Opcode::MulFloat, &SIG_FLOAT_BIN, "bb"),
                    CoreFloatOp::Div => native(Opcode::DivFloat, &SIG_FLOAT_BIN, "bb"),
                    CoreFloatOp::Rem => native(Opcode::RemFloat, &SIG_FLOAT_BIN, "bb"),
                    CoreFloatOp::Neg => native(Opcode::NegFloat, &SIG_FLOAT_UN, "b"),
                    _ => return None,
                });
            }
        },
        Prim::Not => return Some(native(Opcode::Not, &SIG_BOOL_UN, "b")),
        Prim::Cmp { base, op } => return Some(comparison(*base, *op)),
        Prim::Char(op) => op.prim_id(),
        Prim::Text(op) => op.prim_id(),
        Prim::Bytes(op) => op.prim_id(),
        Prim::Unicode16(op) => op.prim_id(),
        Prim::Crypto(op) => op.prim_id(),
        Prim::Regex(op) => op.prim_id(),
        Prim::Compress(op) => op.prim_id(),
        Prim::Tz(op) => op.prim_id(),
        Prim::Json(op) => op.prim_id(),
        Prim::Range(op) => match op.prim_id() {
            Some(id) => id,
            None => {
                return Some(match op {
                    CoreRangeOp::Make => native(Opcode::MakeRange, &SIG_MAKE_RANGE, "bb"),
                    CoreRangeOp::Start => native(Opcode::RangeStart, &SIG_RANGE_BOUND, "b"),
                    CoreRangeOp::End => native(Opcode::RangeEnd, &SIG_RANGE_BOUND, "b"),
                    CoreRangeOp::ToText => Operation {
                        opcode: None,
                        row: 0,
                        sig: &SIG_RANGE_TO_TEXT,
                        params: "b",
                        expansion: Expansion::RangeToText,
                        literal: LiteralOp::None,
                        compare: false,
                        reverse: false,
                    },
                    _ => return None,
                });
            }
        },
        Prim::Time(op) => match op.prim_id() {
            Some(id) => id,
            None => {
                return Some(match op {
                    CoreTimeOp::Sub => native(Opcode::DiffTime, &SIG_DIFF_TIME, "bb"),
                    CoreTimeOp::Add => native(Opcode::AddTime, &SIG_SHIFT_TIME, "bb"),
                    CoreTimeOp::SubDur => native(Opcode::SubTime, &SIG_SHIFT_TIME, "bb"),
                    CoreTimeOp::DurAdd => native(Opcode::AddDuration, &SIG_DUR_BIN, "bb"),
                    CoreTimeOp::DurSub => native(Opcode::SubDuration, &SIG_DUR_BIN, "bb"),
                    CoreTimeOp::DurMul => native(Opcode::ScaleDuration, &SIG_DUR_SCALE, "bb"),
                    CoreTimeOp::DurNeg => native(Opcode::NegDuration, &SIG_DUR_UN, "b"),
                    _ => return None,
                });
            }
        },
        Prim::List { op, .. } => match op {
            ListOp::Lit(_) => {
                let mut out = primitive_op(PrimId::ListAppend);
                out.literal = LiteralOp::List;
                return Some(out);
            }
            ListOp::Zip(_) => return Some(primitive_op(PrimId::ListZip)),
            ListOp::Nullary(n) => match n.prim_id() {
                Some(id) => id,
                None => match n {
                    CoreListNullaryOp::Uncons => {
                        return Some(Operation {
                            opcode: None,
                            row: 0,
                            sig: &SIG_LIST_UNCONS,
                            params: "o",
                            expansion: Expansion::ListUncons,
                            literal: LiteralOp::None,
                            compare: false,
                            reverse: false,
                        });
                    }
                    _ => return None,
                },
            },
        },
        Prim::Map { op, .. } => match op {
            MapOp::Lit(_) => {
                let mut out = primitive_op(PrimId::MapLiteralInsert);
                out.literal = LiteralOp::Map;
                return Some(out);
            }
            MapOp::Nullary(n) => n.prim_id(),
        },
        Prim::Set { op, .. } => op.prim_id(),
        Prim::Eq(_) => return Some(native(Opcode::Equal, &SIG_EQUAL, "bb")),
        Prim::Structural(_) => PrimId::TextStructural,
        Prim::Io(op) => {
            let host = match op {
                IoOp::Process(op, _) => op.host_op_id(),
                IoOp::ProcessSwap(_, _) => HostOpId::ProcessSwap,
                IoOp::Nullary(n) => n.host_op_id(),
                IoOp::ReadText { ro: false } => HostOpId::FilesReadText,
                IoOp::ReadText { ro: true } => HostOpId::ReadfilesReadText,
                IoOp::ReadBytes { ro: false } => HostOpId::FilesReadBytes,
                IoOp::ReadBytes { ro: true } => HostOpId::ReadfilesReadBytes,
                IoOp::List { ro: false } => HostOpId::FilesList,
                IoOp::List { ro: true } => HostOpId::ReadfilesList,
                IoOp::Entries { ro: false } => HostOpId::FilesEntries,
                IoOp::Entries { ro: true } => HostOpId::ReadfilesEntries,
                IoOp::Exists { ro: false } => HostOpId::FilesExists,
                IoOp::Exists { ro: true } => HostOpId::ReadfilesExists,
                IoOp::Within { ro: false } => HostOpId::FilesWithin,
                IoOp::Within { ro: true } => HostOpId::ReadfilesWithin,
            };
            return Some(host_op(host));
        }
    };
    Some(primitive_op(id))
}
