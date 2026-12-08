#![forbid(unsafe_code)]

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{InstBuilder, Value, types};
use mo_bytecode::{CaseShape, LoadError, ParamOwnership, TypeKind};
use mo_def::{Opcode, PrimId};

use crate::abi::{self, JitExit, frame_size_bytes};
use crate::lower::Lower;
use crate::safepoint::{self, Instruction, Scalar};

impl Lower<'_, '_> {
    pub(crate) fn try_direct_op(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
        rem_after: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        match inst.opcode {
            Opcode::Const => {
                self.flush_ref_ops();
                let dst_ty = self.def.register_types[a[0] as usize];
                let dst_is_ref = self.file.types.is_reference(dst_ty);
                let dst_packed = a[0] | (u32::from(dst_is_ref) << 16);
                let dst = self.builder.ins().iconst(types::I32, i64::from(dst_packed));
                let k = self.builder.ins().iconst(types::I32, i64::from(a[1]));
                let sig = self.helper_signature(&[types::I32, types::I32], &[]);
                self.helper(abi::CONST_REF, sig, &[dst, k]);
                self.mark_ref_written(a[0]);
                Ok(true)
            }
            Opcode::CaseField => self.lower_case_field(inst),
            Opcode::Field => self.lower_field(inst),
            Opcode::MakeCase => self.lower_make_case(inst, pc, rem_after),
            Opcode::Prim => self.lower_prim(inst, pc, rem_before, rem_after),
            _ => Ok(false),
        }
    }

    fn lower_case_field(&mut self, inst: &Instruction<'_>) -> Result<bool, LoadError> {
        let a = inst.operands;
        let dst = a[0];
        let src = a[1];
        let case_idx = a[2];
        let field_idx = a[3];
        let dst_ty = self.def.register_types[dst as usize];
        if let Some(scalar) = self.scalar_kind(dst)? {
            if scalar == Scalar::Unit {
                return Ok(true);
            }
            if let Some(live_next) = self.readable.get(&inst.next)
                && live_next.binary_search(&(dst as usize)).is_err()
            {
                return Ok(true);
            }
            let Some(kind) = Scalar::kind_for_type(self.file, dst_ty) else {
                return Ok(false);
            };
            self.flush_ref_ops();
            let src_v = self.builder.ins().iconst(types::I32, i64::from(src));
            let field_v = self.builder.ins().iconst(types::I32, i64::from(field_idx));
            let kind_v = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(kind as u32));
            let sig = self.helper_signature(&[types::I32, types::I32, types::I32], &[types::I64]);
            let call = self.helper(abi::CASE_FIELD_SCALAR, sig, &[src_v, field_v, kind_v]);
            let bits = self.builder.inst_results(call)[0];
            self.define_from_bits(dst, bits)?;
            return Ok(true);
        }
        let src_ty = self.def.register_types[src as usize];
        let shape = self.file.types.case_shape(src_ty, case_idx);
        if !matches!(shape, CaseShape::Ref | CaseShape::Boxed) || field_idx > u32::from(u16::MAX) {
            return Ok(false);
        }
        let dst_is_ref = self.file.types.is_reference(dst_ty);
        let packed = field_idx | (u32::from(dst_is_ref) << 16);
        self.flush_ref_ops();
        let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
        let src_v = self.builder.ins().iconst(types::I32, i64::from(src));
        let packed_v = self.builder.ins().iconst(types::I32, i64::from(packed));
        let sig = self.helper_signature(&[types::I32, types::I32, types::I32], &[]);
        self.helper(abi::CASE_FIELD_REF, sig, &[dst_v, src_v, packed_v]);
        self.mark_ref_written(dst);
        Ok(true)
    }

    fn lower_field(&mut self, inst: &Instruction<'_>) -> Result<bool, LoadError> {
        let a = inst.operands;
        let dst = a[0];
        let src = a[1];
        let field_idx = a[2];
        let dst_ty = self.def.register_types[dst as usize];
        if let Some(scalar) = self.scalar_kind(dst)? {
            if scalar == Scalar::Unit {
                return Ok(true);
            }
            if let Some(live_next) = self.readable.get(&inst.next)
                && live_next.binary_search(&(dst as usize)).is_err()
            {
                return Ok(true);
            }
            let Some(kind) = Scalar::kind_for_type(self.file, dst_ty) else {
                return Ok(false);
            };
            self.flush_ref_ops();
            let src_v = self.builder.ins().iconst(types::I32, i64::from(src));
            let field_v = self.builder.ins().iconst(types::I32, i64::from(field_idx));
            let kind_v = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(kind as u32));
            let sig = self.helper_signature(&[types::I32, types::I32, types::I32], &[types::I64]);
            let call = self.helper(abi::FIELD_SCALAR, sig, &[src_v, field_v, kind_v]);
            let bits = self.builder.inst_results(call)[0];
            self.define_from_bits(dst, bits)?;
            return Ok(true);
        }
        if field_idx > u32::from(u16::MAX) {
            return Ok(false);
        }
        let dst_is_ref = self.file.types.is_reference(dst_ty);
        let packed = field_idx | (u32::from(dst_is_ref) << 16);
        self.flush_ref_ops();
        let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
        let src_v = self.builder.ins().iconst(types::I32, i64::from(src));
        let packed_v = self.builder.ins().iconst(types::I32, i64::from(packed));
        let sig = self.helper_signature(&[types::I32, types::I32, types::I32], &[]);
        self.helper(abi::FIELD_REF, sig, &[dst_v, src_v, packed_v]);
        self.mark_ref_written(dst);
        Ok(true)
    }

    fn lower_make_case(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_after: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        let dst = a[0];
        let ty = a[1];
        let tag = a[2];
        let fields = &a[3..];
        let dst_ty = self.def.register_types[dst as usize];
        let dst_is_ref = self.file.types.is_reference(dst_ty);
        let shape = self.file.types.case_shape(ty, tag);
        match shape {
            CaseShape::Empty if fields.is_empty() && tag <= u32::from(u16::MAX) => {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let packed = tag | (u32::from(dst_is_ref) << 16);
                let tag_v = self.builder.ins().iconst(types::I32, i64::from(packed));
                let sig = self.helper_signature(&[types::I32, types::I32], &[]);
                self.helper(abi::MAKE_CASE_EMPTY_REF, sig, &[dst_v, tag_v]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            CaseShape::Inline if fields.len() == 1 && tag <= u32::from(u16::MAX) => {
                let f0_ty = self.def.register_types[fields[0] as usize];
                let Some(kind) = Scalar::kind_for_type(self.file, f0_ty) else {
                    return Ok(false);
                };
                self.flush_ref_ops();
                let bits = self.use_reg_bits(fields[0])?;
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let packed = tag | (u32::from(dst_is_ref) << 16);
                let tag_v = self.builder.ins().iconst(types::I32, i64::from(packed));
                let kind_v = self
                    .builder
                    .ins()
                    .iconst(types::I32, i64::from(kind as u32));
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I32, types::I64], &[]);
                self.helper(abi::MAKE_CASE_INLINE, sig, &[dst_v, tag_v, kind_v, bits]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            CaseShape::Boxed if (1..=3).contains(&fields.len()) => {
                let Some(layout_idx) = self.file.types.find_case_layout(ty, tag) else {
                    return Ok(false);
                };
                let mut packed = fields.len() as u32;
                let mut vals = [None; 3];
                for (i, &reg) in fields.iter().enumerate() {
                    let fty = self.def.register_types[reg as usize];
                    let Some(kind) = Scalar::kind_for_type(self.file, fty) else {
                        return Ok(false);
                    };
                    packed |= (kind as u32) << (4 + i * 4);
                    vals[i] = Some(self.use_reg_bits(reg)?);
                }
                self.flush_ref_ops();
                let zero = self.builder.ins().iconst(types::I64, 0);
                let f0 = vals[0].unwrap_or(zero);
                let f1 = vals[1].unwrap_or(zero);
                let f2 = vals[2].unwrap_or(zero);
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let layout_v = self.builder.ins().iconst(types::I32, i64::from(layout_idx));
                let packed_v = self.builder.ins().iconst(types::I32, i64::from(packed));
                let sig = self.helper_signature(
                    &[
                        types::I32,
                        types::I32,
                        types::I32,
                        types::I64,
                        types::I64,
                        types::I64,
                    ],
                    &[types::I32],
                );
                let call = self.helper(
                    abi::MAKE_CASE_BOXED_SCALARS,
                    sig,
                    &[dst_v, layout_v, packed_v, f0, f1, f2],
                );
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(dst);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn lower_prim(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
        rem_after: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        let dst = a[0];
        let Some(prim) = PrimId::from_u32(a[1]) else {
            return Ok(false);
        };
        let args = &a[3..];
        match prim {
            PrimId::SetHas if args.len() == 2 && self.is_int_reg(args[1]) => {
                self.flush_ref_ops();
                let set_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let elem = self.use_reg(args[1])?;
                let zero = self.builder.ins().iconst(types::I32, 0);
                let sig =
                    self.helper_signature(&[types::I32, types::I64, types::I32], &[types::I32]);
                let call = self.helper(abi::SET_HAS_INT_CALL, sig, &[set_v, elem, zero]);
                let res = self.builder.inst_results(call)[0];
                let b = self.builder.ins().ireduce(types::I8, res);
                self.define(dst, b)?;
                Ok(true)
            }
            PrimId::SetAdd if args.len() == 2 && self.is_int_reg(args[1]) => {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let set_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let elem = self.use_reg(args[1])?;
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I64], &[types::I32]);
                let call = self.helper(abi::SET_ADD_INT, sig, &[dst_v, set_v, elem]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::ListAppend if args.len() == 2 && self.is_int_reg(args[1]) => {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let list_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let elem = self.use_reg(args[1])?;
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I64], &[types::I32]);
                let call = self.helper(abi::LIST_APPEND_INT, sig, &[dst_v, list_v, elem]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::ListGet if args.len() == 2 && self.is_int_reg(args[1]) => {
                let result_ty = self.def.register_types[dst as usize];
                let shape = self.file.types.case_shape(result_ty, 1);
                let helper_off = if shape == CaseShape::Inline
                    && self
                        .file
                        .types
                        .get(self.file.types.get(result_ty).cases[1].fields[0].ty)
                        .kind
                        == TypeKind::Int
                {
                    abi::LIST_GET_INT
                } else if shape == CaseShape::Ref {
                    abi::LIST_GET_REF
                } else {
                    return Ok(false);
                };
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let list_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let idx = self.use_reg(args[1])?;
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I64], &[types::I32]);
                let call = self.helper(helper_off, sig, &[dst_v, list_v, idx]);
                let tag = self.builder.inst_results(call)[0];
                self.mark_ref_written(dst);
                self.last_choice_tag = Some((dst, tag));
                Ok(true)
            }
            PrimId::ListSize if args.len() == 1 => {
                self.flush_ref_ops();
                let list_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let sig = self.helper_signature(&[types::I32], &[types::I64]);
                let call = self.helper(abi::LIST_SIZE, sig, &[list_v]);
                let len = self.builder.inst_results(call)[0];
                self.define(dst, len)?;
                Ok(true)
            }
            PrimId::MapSize if args.len() == 1 => {
                self.flush_ref_ops();
                let map_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let sig = self.helper_signature(&[types::I32], &[types::I64]);
                let call = self.helper(abi::MAP_SIZE, sig, &[map_v]);
                let len = self.builder.inst_results(call)[0];
                self.define(dst, len)?;
                Ok(true)
            }
            PrimId::MapGet if args.len() == 2 && self.is_int_reg(args[1]) => {
                let result_ty = self.def.register_types[dst as usize];
                let shape = self.file.types.case_shape(result_ty, 1);
                if shape != CaseShape::Inline
                    || self
                        .file
                        .types
                        .get(self.file.types.get(result_ty).cases[1].fields[0].ty)
                        .kind
                        != TypeKind::Int
                {
                    return Ok(false);
                }
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let map_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let key = self.use_reg(args[1])?;
                let ty_v = self.builder.ins().iconst(types::I32, i64::from(result_ty));
                let sig = self.helper_signature(
                    &[types::I32, types::I32, types::I64, types::I32],
                    &[types::I32],
                );
                let call = self.helper(abi::MAP_GET_INT, sig, &[dst_v, map_v, key, ty_v]);
                let tag = self.builder.inst_results(call)[0];
                self.mark_ref_written(dst);
                self.last_choice_tag = Some((dst, tag));
                Ok(true)
            }
            PrimId::MapSet
                if args.len() == 3 && self.is_int_reg(args[1]) && self.is_int_reg(args[2]) =>
            {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let map_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let key = self.use_reg(args[1])?;
                let val = self.use_reg(args[2])?;
                let sig = self.helper_signature(
                    &[types::I32, types::I32, types::I64, types::I64],
                    &[types::I32],
                );
                let call = self.helper(abi::MAP_SET_INT, sig, &[dst_v, map_v, key, val]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::TextByteCount if args.len() == 1 => {
                self.flush_ref_ops();
                let txt_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let sig = self.helper_signature(&[types::I32], &[types::I64]);
                let call = self.helper(abi::TEXT_BYTE_COUNT, sig, &[txt_v]);
                let len = self.builder.inst_results(call)[0];
                self.define(dst, len)?;
                Ok(true)
            }
            PrimId::TextTrim | PrimId::TextTrimStart | PrimId::TextTrimEnd if args.len() == 1 => {
                let mode = match prim {
                    PrimId::TextTrim => 0,
                    PrimId::TextTrimStart => 1,
                    _ => 2,
                };
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let txt_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let mode_v = self.builder.ins().iconst(types::I32, mode);
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I32], &[types::I32]);
                let call = self.helper(abi::TEXT_TRIM, sig, &[dst_v, txt_v, mode_v]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::TextAsciiLowercase | PrimId::TextAsciiUppercase if args.len() == 1 => {
                let upper = i64::from(prim == PrimId::TextAsciiUppercase);
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let txt_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let up_v = self.builder.ins().iconst(types::I32, upper);
                let sig =
                    self.helper_signature(&[types::I32, types::I32, types::I32], &[types::I32]);
                let call = self.helper(abi::TEXT_ASCII_CASE, sig, &[dst_v, txt_v, up_v]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::TextWords if args.len() == 1 => {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let txt_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let sig = self.helper_signature(&[types::I32, types::I32], &[types::I32]);
                let call = self.helper(abi::TEXT_WORDS, sig, &[dst_v, txt_v]);
                let err = self.builder.inst_results(call)[0];
                self.guard_oom(err, pc, rem_after);
                self.mark_ref_written(dst);
                Ok(true)
            }
            PrimId::TextReplace if args.len() == 3 => {
                self.flush_ref_ops();
                let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
                let txt_v = self.builder.ins().iconst(types::I32, i64::from(args[0]));
                let pat_v = self.builder.ins().iconst(types::I32, i64::from(args[1]));
                let rep_v = self.builder.ins().iconst(types::I32, i64::from(args[2]));
                let sig = self.helper_signature(
                    &[types::I32, types::I32, types::I32, types::I32],
                    &[types::I32],
                );
                let call = self.helper(abi::TEXT_REPLACE, sig, &[dst_v, txt_v, pat_v, rep_v]);
                let status = self.builder.inst_results(call)[0];
                let ok = self.builder.ins().icmp_imm_s(IntCC::Equal, status, 0);
                let slow_or_oom = self.builder.create_block();
                let cont = self.builder.create_block();
                self.builder.set_cold_block(slow_or_oom);
                self.builder.ins().brif(ok, cont, &[], slow_or_oom, &[]);

                self.builder.switch_to_block(slow_or_oom);
                let is_oom = self.builder.ins().icmp_imm_s(IntCC::Equal, status, 1);
                let oom_blk = self.builder.create_block();
                let slow_blk = self.builder.create_block();
                self.builder.set_cold_block(oom_blk);
                self.builder.set_cold_block(slow_blk);
                self.builder.ins().brif(is_oom, oom_blk, &[], slow_blk, &[]);

                self.builder.switch_to_block(oom_blk);
                let readable = self.readable[&pc].clone();
                self.spill(&readable);
                let at = self.builder.ins().iconst(types::I32, i64::from(pc));
                let oom_sig = self.helper_signature(&[types::I32, types::I64], &[]);
                self.helper(abi::OOM, oom_sig, &[at, rem_after]);
                let trap_code = self
                    .builder
                    .ins()
                    .iconst(types::I32, i64::from(JitExit::Trap as u32));
                self.builder.ins().return_(&[trap_code]);

                self.builder.switch_to_block(slow_blk);
                self.spill(&readable);
                let _ = self.vm_step(pc, rem_before);
                self.builder.ins().jump(cont, &[]);

                self.builder.switch_to_block(cont);
                self.mark_ref_written(args[0]);
                self.mark_ref_written(dst);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn try_inline_set_has_call(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        if a.len() != 4 {
            return Ok(false);
        }
        let dst = a[0];
        let callee_idx = a[1];
        let set_reg = a[2];
        let elem_reg = a[3];
        if !self.is_int_reg(elem_reg) {
            return Ok(false);
        }
        let Some(callee_def) = self.file.functions.get(callee_idx as usize) else {
            return Ok(false);
        };
        if callee_def.parameters.len() != 2
            || !callee_def.capture_types.is_empty()
            || callee_def.register_types.len() != 3
            || callee_def.parameters[0].ownership != ParamOwnership::Borrowed
            || self.file.types.get(callee_def.parameters[1].ty).kind != TypeKind::Int
            || self.file.types.get(callee_def.result_type).kind != TypeKind::Bool
        {
            return Ok(false);
        }
        let Ok(first) = safepoint::instruction(callee_def, 0) else {
            return Ok(false);
        };
        if first.opcode != Opcode::Prim
            || first.operands.len() != 5
            || PrimId::from_u32(first.operands[1]) != Some(PrimId::SetHas)
            || first.operands[0] != 2
            || first.operands[3] != 0
            || first.operands[4] != 1
        {
            return Ok(false);
        }
        let Ok(second) = safepoint::instruction(callee_def, first.next) else {
            return Ok(false);
        };
        if second.opcode != Opcode::Ret
            || second.operands != [2]
            || second.next as usize != callee_def.code.len()
        {
            return Ok(false);
        }
        let low_budget = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, rem_before, 3);
        let fallback = self.builder.create_block();
        let fast_blk = self.builder.create_block();
        self.builder.set_cold_block(fallback);
        self.builder
            .ins()
            .brif(low_budget, fallback, &[], fast_blk, &[]);

        self.builder.switch_to_block(fast_blk);
        let set_v = self.builder.ins().iconst(types::I32, i64::from(set_reg));
        let elem = self.use_reg(elem_reg)?;
        let bytes = frame_size_bytes(3) as i64;
        let bytes_v = self.builder.ins().iconst(types::I32, bytes);
        let sig = self.helper_signature(&[types::I32, types::I64, types::I32], &[types::I32]);
        let call = self.helper(abi::SET_HAS_INT_CALL, sig, &[set_v, elem, bytes_v]);
        let res = self.builder.inst_results(call)[0];
        let limit_hit = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
        let cont = self.builder.create_block();
        self.builder.ins().brif(limit_hit, fallback, &[], cont, &[]);

        self.builder.switch_to_block(fallback);
        let readable = self.readable[&pc].clone();
        self.spill(&readable);
        self.leave(pc, rem_before, JitExit::Interpret);

        self.builder.switch_to_block(cont);
        let b = self.builder.ins().ireduce(types::I8, res);
        self.define(dst, b)?;
        let rem_after = self.builder.ins().iadd_imm_s(rem_before, -3);
        self.builder.def_var(self.budget, rem_after);
        self.jump(inst.next)?;
        Ok(true)
    }

    pub(crate) fn try_map_update_leaf_call(
        &mut self,
        inst: &Instruction<'_>,
        pc: u32,
        rem_before: Value,
    ) -> Result<bool, LoadError> {
        let a = inst.operands;
        if a.len() != 6 {
            return Ok(false);
        }
        let dst = a[0];
        let callee = a[1];
        let map_reg = a[2];
        let key_reg = a[3];
        let def_reg = a[4];
        let fn_reg = a[5];
        if !self.is_int_reg(key_reg)
            || !self.is_int_reg(def_reg)
            || self
                .file
                .types
                .get(self.def.register_types[map_reg as usize])
                .kind
                != TypeKind::Map
            || self
                .file
                .types
                .get(self.def.register_types[dst as usize])
                .kind
                != TypeKind::Map
        {
            return Ok(false);
        }
        let pc_v = self.builder.ins().iconst(types::I32, i64::from(pc));
        let dst_v = self.builder.ins().iconst(types::I32, i64::from(dst));
        let callee_v = self.builder.ins().iconst(types::I32, i64::from(callee));
        let map_v = self.builder.ins().iconst(types::I32, i64::from(map_reg));
        let key = self.use_reg(key_reg)?;
        let default = self.use_reg(def_reg)?;
        let fn_v = self.builder.ins().iconst(types::I32, i64::from(fn_reg));
        let sig = self.helper_signature(
            &[
                types::I32,
                types::I64,
                types::I32,
                types::I32,
                types::I32,
                types::I64,
                types::I64,
                types::I32,
            ],
            &[types::I64],
        );
        let call = self.helper(
            abi::MAP_UPDATE_INT_LEAF,
            sig,
            &[pc_v, rem_before, dst_v, callee_v, map_v, key, default, fn_v],
        );
        let new_budget = self.builder.inst_results(call)[0];
        let miss = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, new_budget, 0);
        let fallback = self.builder.create_block();
        let cont = self.builder.create_block();
        self.builder.set_cold_block(fallback);
        self.builder.ins().brif(miss, fallback, &[], cont, &[]);

        self.builder.switch_to_block(fallback);
        let readable = self.readable[&pc].clone();
        self.spill(&readable);
        if let Some(id) = self.ids.get(callee as usize).copied().flatten() {
            self.direct_call(id, inst, pc, rem_before)?;
        } else {
            self.leave(pc, rem_before, JitExit::Interpret);
        }

        self.builder.switch_to_block(cont);
        self.builder.def_var(self.budget, new_budget);
        self.jump(inst.next)?;
        Ok(true)
    }

    fn is_int_reg(&self, reg: u32) -> bool {
        self.def
            .register_types
            .get(reg as usize)
            .is_some_and(|&ty| self.file.types.get(ty).kind == TypeKind::Int)
    }
}
