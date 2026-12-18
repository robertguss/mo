use mo_check::{
    AbilityImplementationKind, CheckedExprId, CheckedExpression, ModuleId, ProofId, ServiceReply,
    SourceAbility,
};
use mo_core::{
    Arm, CoreInteger, CoreNatural, Expr, ExprId, FnKind, IoOp, ListOp, Lit, MapOp, Param, Prim,
    ServiceTool, SimOp, Ty, TyId,
};
use mo_def::ErrorCode;
use mo_def::core_ops::{
    CoreBase, CoreCmpOp, CoreFilesOp, CoreIntOp, CoreIoNullaryOp, CoreListNullaryOp,
    CoreMapNullaryOp, CoreNativeRoute, CoreSetOp,
};
use mo_syntax::{SyntaxKind, TokenKind};

use crate::abilities::{
    lower_compare, lower_from_json, lower_json_decode_call, lower_json_schema,
    lower_sqlite_decode_call, lower_to_json,
};
use crate::context::{LowerResult, Lowering, UNSET_EXPR};
use crate::cps::{BodyLowerer, ContinuationKind};
use crate::scalar::{lower_error_text, lower_operator, lower_to_text};
use crate::types::{lower_ctors, lower_customizer_fn, lower_instance, lower_proof};

fn new_generated_fn(
    p: &mut Lowering<'_>,
    module: ModuleId,
    suffix: &str,
    params: Vec<Param>,
    ret_ty: TyId,
) -> LowerResult<usize> {
    let mod_name = p.module_name(module).to_string();
    let name = p.concat_text(&mod_name, suffix, "")?;
    let idx = p.push_instance(
        module,
        name.clone(),
        FnKind::Function,
        ret_ty,
        name,
        p.lower_span(p.span),
    )?;
    let const_count = p.program.constants.len() as u32;
    let digits = p.number_text(u64::from(const_count))?;
    let pcount = params.len();
    let inst = &mut p.instances[idx];
    inst.const_prefix = const_count;
    inst.fun.const_count = CoreNatural { digits };
    inst.fun.params = params;
    inst.meta.body.params = vec![None; pcount];
    Ok(idx)
}

pub(crate) fn lower_cps_kind(b: &BodyLowerer<'_, '_>, r: &CheckedExpression) -> SyntaxKind {
    if r.operation != TokenKind::Eof {
        return SyntaxKind::Binary;
    }
    let s = b.p.syntax_node(b.syntax_module, r.syntax);
    match s.kind {
        SyntaxKind::Postfix => s
            .children
            .last()
            .copied()
            .flatten()
            .map_or(s.kind, |c| b.syntax_kind(c)),
        SyntaxKind::BinaryChain => SyntaxKind::Binary,
        SyntaxKind::Prefix => SyntaxKind::Negate,
        other => other,
    }
}

pub(crate) fn lower_cps_ability(
    b: &mut BodyLowerer<'_, '_>,
    r: &CheckedExpression,
    wanted: SourceAbility,
    operand: Option<CheckedExprId>,
) -> LowerResult<ProofId> {
    for ab in &r.abilities {
        b.p.work(1)?;
        if ab.operand == operand
            && b.p.proof(ab.implementation).user_ability.is_none()
            && b.p.proof(ab.implementation).ability == wanted
        {
            return Ok(ab.implementation);
        }
    }
    b.p.refuse(
        ErrorCode::LowerUnfinished,
        "this operation has no selected ability proof",
    )
}

pub(crate) fn lower_cps_ability_native(r: &CheckedExpression) -> bool {
    matches!(r.native.as_deref(), Some("to_text" | "compare" | "to_json"))
}

pub(crate) fn lower_cps_direct_function(b: &BodyLowerer<'_, '_>, r: &CheckedExpression) -> bool {
    if r.user_ability.is_some() {
        if r.operands.is_empty() {
            return true;
        }
        let callee = b.row(r.operands[0]);
        return callee.operands.is_empty() && callee.user_ability == r.user_ability;
    }
    let Some(sym) = r.symbol else {
        return false;
    };
    if b.p.program.interfaces.symbol(sym).decl_kind != SyntaxKind::Fn {
        return false;
    }
    if r.operands.is_empty() {
        return true;
    }
    let callee = b.row(r.operands[0]);
    callee.operands.is_empty() && callee.symbol == Some(sym)
}

fn list_sum(b: &mut BodyLowerer<'_, '_>, number: TyId, values: ExprId) -> LowerResult<ExprId> {
    let int_src = b.p.types_overlay.builtin("Int");
    let pos_ty = b.lower_ty(int_src)?;
    let mut zero = b.p.expr_int(0)?;
    if !matches!(b.p.core_ty(number), Ty::Int) {
        let convert = match b.p.core_ty(number) {
            Ty::BigInt => CoreIntOp::ToBig,
            Ty::Decimal => CoreIntOp::ToDecimal,
            Ty::Float => CoreIntOp::ToFloat,
            _ => {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "invalid List.sum element type");
            }
        };
        zero = b.cps_unary(Prim::Int(convert), zero)?;
    }

    let list_name = b.p.fresh()?;
    let end_name = b.p.fresh()?;
    let done_k = b.alloc_cont(ContinuationKind::Jump)?;
    {
        let dn = b.p.fresh()?;
        let c = b.cont_mut(done_k);
        c.name = dn;
        c.result = true;
    }
    let (exit_join, exit_param) = b.cps_join(done_k, Some(number))?;
    let exit_param_name = exit_param.unwrap_or_default();
    let exit_body = b.p.expr_var(exit_param_name)?;
    if let Expr::Join { body, .. } = b.p.arena.expr_mut(exit_join) {
        *body = exit_body;
    }

    let again_k = b.alloc_cont(ContinuationKind::Jump)?;
    let again_pos = b.p.fresh()?;
    {
        let an = b.p.fresh()?;
        let c = b.cont_mut(again_k);
        c.name = an;
        c.result = true;
        c.position = again_pos.clone();
        c.position_type = Some(pos_ty);
    }
    let (round_join, acc_param) = b.cps_join(again_k, Some(number))?;
    let acc_name = acc_param.unwrap_or_default();

    let pos_v0 = b.p.expr_var(again_pos.clone())?;
    let end_v = b.p.expr_var(end_name.clone())?;
    let cmp_cond = b.p.expr_prim(
        Prim::Cmp {
            base: CoreBase::Int,
            op: CoreCmpOp::Lt,
        },
        vec![pos_v0, end_v],
    )?;
    let acc_v0 = b.p.expr_var(acc_name.clone())?;
    let else_jump = b.cps_jump(done_k, Some(acc_v0))?;

    let list_v1 = b.p.expr_var(list_name.clone())?;
    let pos_v1 = b.p.expr_var(again_pos.clone())?;
    let get_expr = b.p.expr_prim(
        Prim::List {
            ty: number,
            op: ListOp::Nullary(CoreListNullaryOp::Get),
        },
        vec![list_v1, pos_v1],
    )?;
    let impossible = b.p.expr_stop("unreachable list index")?;
    let elem_var = b.p.fresh()?;
    let pos_v2 = b.p.expr_var(again_pos)?;
    let one = b.p.expr_int(1)?;
    let step =
        b.p.expr_prim(Prim::Int(CoreIntOp::Add), vec![pos_v2, one])?;
    b.cont_mut(again_k).extra = Some(step);

    let acc_v1 = b.p.expr_var(acc_name)?;
    let elem_v = b.p.expr_var(elem_var.clone())?;
    let plus_op = lower_operator(b.p, TokenKind::Plus, number, Some(number))?;
    let summed = b.p.expr_prim(plus_op, vec![acc_v1, elem_v])?;
    let some_body = b.cps_jump(again_k, Some(summed))?;

    let none_ctor = b.p.copy_text("None")?;
    let some_ctor = b.p.copy_text("Some")?;
    let select = b.p.alloc_expr(Expr::Case {
        expr: get_expr,
        arms: vec![
            Arm {
                ctor: none_ctor,
                names: Vec::new(),
                body: impossible,
            },
            Arm {
                ctor: some_ctor,
                names: vec![elem_var],
                body: some_body,
            },
        ],
    })?;
    let check_if = b.p.expr_if(cmp_cond, select, else_jump)?;
    let init_pos = b.p.expr_int(0)?;
    b.cont_mut(again_k).extra = Some(init_pos);
    let init_jump = b.cps_jump(again_k, Some(zero))?;
    if let Expr::Join { body, rest, .. } = b.p.arena.expr_mut(round_join) {
        *body = check_if;
        *rest = init_jump;
    }
    if let Expr::Join { rest, .. } = b.p.arena.expr_mut(exit_join) {
        *rest = round_join;
    }

    let list_v0 = b.p.expr_var(list_name.clone())?;
    let size_expr = b.cps_unary(
        Prim::List {
            ty: number,
            op: ListOp::Nullary(CoreListNullaryOp::Size),
        },
        list_v0,
    )?;
    let size_let = b.cps_let(end_name, size_expr)?;
    if let Expr::Let { body, .. } = b.p.arena.expr_mut(size_let) {
        *body = exit_join;
    }
    let held = b.cps_let(list_name, values)?;
    if let Expr::Let { body, .. } = b.p.arena.expr_mut(held) {
        *body = size_let;
    }
    Ok(held)
}

fn project_actor_reply(
    b: &mut BodyLowerer<'_, '_>,
    reply_kind: ServiceReply,
    projected_ty: TyId,
    raw_val: ExprId,
) -> LowerResult<ExprId> {
    match reply_kind {
        ServiceReply::ReadOnly => Ok(raw_val),
        ServiceReply::Update => b.p.expr_proj(raw_val, 1),
        ServiceReply::ResultUpdate => {
            let pair_v = b.p.fresh()?;
            let err_v = b.p.fresh()?;
            let pv = b.p.expr_var(pair_v.clone())?;
            let proj = b.p.expr_proj(pv, 1)?;
            let ok_ctor = b.p.copy_text("Ok")?;
            let err_ctor = b.p.copy_text("Error")?;
            let ok_con = b.p.expr_con(projected_ty, ok_ctor.clone(), vec![proj])?;
            let ev = b.p.expr_var(err_v.clone())?;
            let err_con = b.p.expr_con(projected_ty, err_ctor.clone(), vec![ev])?;
            b.p.alloc_expr(Expr::Case {
                expr: raw_val,
                arms: vec![
                    Arm {
                        ctor: ok_ctor,
                        names: vec![pair_v],
                        body: ok_con,
                    },
                    Arm {
                        ctor: err_ctor,
                        names: vec![err_v],
                        body: err_con,
                    },
                ],
            })
        }
    }
}

fn receiver_ty_for_collection(
    b: &mut BodyLowerer<'_, '_>,
    r: &CheckedExpression,
    result: TyId,
    allow_bare_result: bool,
) -> LowerResult<TyId> {
    let mut recv = if r.operands.is_empty() {
        match b.p.core_ty(result) {
            Ty::Fn { params, .. } => params[0],
            _ if allow_bare_result => result,
            _ => result,
        }
    } else {
        let src_row = r.receiver.unwrap_or(r.operands[0]);
        b.lower_ty(b.row(src_row).ty)?
    };
    if let Ty::Fn { params, .. } = b.p.core_ty(recv) {
        recv = params[0];
    }
    Ok(recv)
}

pub(crate) fn lower_cps_application(
    b: &mut BodyLowerer<'_, '_>,
    row_id: CheckedExprId,
    args: Vec<ExprId>,
) -> LowerResult<ExprId> {
    let r = b.row(row_id);
    let result = b.lower_ty(r.ty)?;

    if let Some((ab_sym, method_idx)) = r.user_ability {
        let Some(ab_use) = r
            .abilities
            .iter()
            .find(|ab| b.p.proof(ab.implementation).user_ability == Some(ab_sym))
        else {
            return b.p.refuse(
                ErrorCode::LowerUnfinished,
                "user ability call missing proof",
            );
        };
        let mut proof = ab_use.implementation;
        let mut subst = b.subst;
        lower_proof(b.p, &mut proof, &mut subst)?;
        let Some(m_proof) =
            b.p.proof(proof)
                .user_methods
                .get(method_idx as usize)
                .cloned()
        else {
            return b.p.refuse(
                ErrorCode::LowerUnfinished,
                "user ability method missing proof",
            );
        };
        let inst = lower_customizer_fn(
            b.p,
            m_proof.function,
            &m_proof.arguments,
            &m_proof.parts,
            &m_proof.part_parameters,
            subst,
            b.owner,
            b.depth,
        )?;
        let fn_name = b.p.instances[inst].fun.name.clone();
        return b.p.expr_call(fn_name, args);
    }

    if r.operation != TokenKind::Eof {
        let left = b.lower_ty(b.row(r.operands[0]).ty)?;
        let right = if args.len() == 2 {
            Some(b.lower_ty(b.row(r.operands[1]).ty)?)
        } else {
            None
        };
        if matches!(
            r.operation,
            TokenKind::Lt | TokenKind::Le | TokenKind::Gt | TokenKind::Ge
        ) {
            for ab in &r.abilities {
                b.p.work(1)?;
                if ab.operand != Some(r.operands[0])
                    || b.p.proof(ab.implementation).user_ability.is_some()
                    || b.p.proof(ab.implementation).ability != SourceAbility::Order
                {
                    continue;
                }
                let mut proof = ab.implementation;
                let mut subst = b.subst;
                lower_proof(b.p, &mut proof, &mut subst)?;
                if b.p.proof(proof).kind == AbilityImplementationKind::Native {
                    continue;
                }
                let order_src = b.p.types_overlay.builtin("Ordering");
                let order_ty = b.lower_ty(order_src)?;
                let cmp = lower_compare(b.p, proof, subst, b.owner, b.depth, args[0], args[1])?;
                let target_ctor = if matches!(r.operation, TokenKind::Lt | TokenKind::Ge) {
                    "Less"
                } else {
                    "Greater"
                };
                let target_s = b.p.copy_text(target_ctor)?;
                let target = b.p.expr_con(order_ty, target_s, Vec::new())?;
                let mut eq = b.p.expr_prim(Prim::Eq(order_ty), vec![cmp, target])?;
                if matches!(r.operation, TokenKind::Le | TokenKind::Ge) {
                    eq = b.cps_unary(Prim::Not, eq)?;
                }
                return Ok(eq);
            }
        }
        if matches!(b.p.core_ty(left), Ty::Unit)
            && matches!(
                r.operation,
                TokenKind::Lt | TokenKind::Le | TokenKind::Gt | TokenKind::Ge
            )
        {
            return b
                .p
                .expr_bool(matches!(r.operation, TokenKind::Le | TokenKind::Ge));
        }
        let op = lower_operator(b.p, r.operation, left, right)?;
        let e = b.p.expr_prim(op, args)?;
        if r.operation == TokenKind::Ne {
            return b.p.expr_prim(Prim::Not, vec![e]);
        }
        return Ok(e);
    }

    if let Some(native) = r.native.as_deref() {
        if let Some(member) = native.strip_prefix("Actor.") {
            match member {
                "start" | "start_at" => {
                    let desc = b.p.number_text(u64::from(r.service.map_or(0, |s| s.0)))?;
                    let sim_op = SimOp::Start {
                        descriptor: CoreNatural { digits: desc },
                    };
                    let sargs = if member == "start" {
                        b.p.charge_alloc(1, 40, 8)?;
                        let digits = b.p.copy_text("1767225600000000")?;
                        let tlit = b.p.alloc_expr(Expr::Lit(Lit::Time(CoreInteger {
                            digits,
                            negative: false,
                        })))?;
                        vec![tlit]
                    } else {
                        args
                    };
                    return b.p.expr_prim(Prim::Sim(sim_op), sargs);
                }
                "advance" | "crash" | "restart" => {
                    let sim_op = match member {
                        "advance" => SimOp::Advance,
                        "crash" => SimOp::Crash,
                        _ => SimOp::Restart,
                    };
                    return b.p.expr_prim(Prim::Sim(sim_op), args);
                }
                "state" => {
                    let svc_idx = r.service.map_or(0, |s| s.0 as usize);
                    let (tool_idx, opt_state_ty) =
                        if let Some(cached) = b.p.actor_state_tools[svc_idx] {
                            cached
                        } else {
                            let svc_mod = b.p.program.services[svc_idx].module;
                            let state_src = b.p.program.services[svc_idx].state;
                            let state_ty = b.lower_ty(state_src)?;
                            let opt_base = b.p.types_overlay.builtin("Option");
                            let base_src = b.p.source_type(opt_base).clone();
                            let state_height = b.p.source_type(state_src).height;
                            let opt_src = b.p.types_overlay.alloc(mo_check::SourceType {
                                kind: base_src.kind,
                                name: base_src.name,
                                module: base_src.module,
                                owner: base_src.owner,
                                arguments: vec![state_src],
                                height: state_height.saturating_add(1),
                                param_index: None,
                                parameters: 0,
                            });
                            let opt_state_ty = b.lower_ty(opt_src)?;
                            let time_src = b.p.types_overlay.builtin("Time");
                            let time_ty = b.lower_ty(time_src)?;
                            let s_var = b.p.fresh()?;
                            let n_var = b.p.fresh()?;
                            let params = vec![
                                b.p.make_param(s_var.clone(), state_ty)?,
                                b.p.make_param(n_var, time_ty)?,
                            ];
                            let suffix = format!(".%actor.state.{svc_idx}");
                            let inst_idx =
                                new_generated_fn(b.p, svc_mod, &suffix, params, opt_state_ty)?;
                            let some_ctor = b.p.copy_text("Some")?;
                            let s_ref = b.p.expr_var(s_var)?;
                            let body = b.p.expr_con(opt_state_ty, some_ctor, vec![s_ref])?;
                            b.p.instances[inst_idx].fun.body = body;
                            b.p.instances[inst_idx].body_set = true;
                            let fn_index = b.p.instances[inst_idx].index;
                            let tname = b.p.copy_text("%actor.state")?;
                            let tool_idx = b.p.actor_base_tool_counts[svc_idx];
                            b.p.extra_service_tools.push((
                                svc_idx,
                                ServiceTool {
                                    name: tname,
                                    function: fn_index,
                                    read_only: true,
                                    description: String::new(),
                                    argument_names: Vec::new(),
                                },
                            ));
                            b.p.actor_state_tools[svc_idx] = Some((tool_idx, opt_state_ty));
                            (tool_idx, opt_state_ty)
                        };
                    let desc = b.p.number_text(svc_idx as u64)?;
                    let tool_num = b.p.number_text(tool_idx as u64)?;
                    let sent = b.p.expr_prim(
                        Prim::Sim(SimOp::Send {
                            descriptor: CoreNatural { digits: desc },
                            tool: CoreNatural { digits: tool_num },
                            arguments: Vec::new(),
                            result: opt_state_ty,
                        }),
                        args,
                    )?;
                    let ok_ctor = b.p.copy_text("Ok")?;
                    let err_ctor = b.p.copy_text("Error")?;
                    let some_ctor = b.p.copy_text("Some")?;
                    let none_ctor = b.p.copy_text("None")?;
                    let opt_v = b.p.fresh()?;
                    let st_v = b.p.fresh()?;
                    let err_v = b.p.fresh()?;
                    let opt_e = b.p.expr_var(opt_v.clone())?;
                    let st_e = b.p.expr_var(st_v.clone())?;
                    let ok_res = b.p.expr_con(result, ok_ctor.clone(), vec![st_e])?;
                    let none_stop = b.p.expr_stop("actor state unavailable")?;
                    let unwrapped = b.p.alloc_expr(Expr::Case {
                        expr: opt_e,
                        arms: vec![
                            Arm {
                                ctor: none_ctor,
                                names: Vec::new(),
                                body: none_stop,
                            },
                            Arm {
                                ctor: some_ctor,
                                names: vec![st_v],
                                body: ok_res,
                            },
                        ],
                    })?;
                    let ev_e = b.p.expr_var(err_v.clone())?;
                    let err_res = b.p.expr_con(result, err_ctor.clone(), vec![ev_e])?;
                    return b.p.alloc_expr(Expr::Case {
                        expr: sent,
                        arms: vec![
                            Arm {
                                ctor: ok_ctor,
                                names: vec![opt_v],
                                body: unwrapped,
                            },
                            Arm {
                                ctor: err_ctor,
                                names: vec![err_v],
                                body: err_res,
                            },
                        ],
                    });
                }
                "call" | "send" => {
                    let is_send = member == "send";
                    let svc_idx = r.service.map_or(0, |s| s.0 as usize);
                    let tool_idx = r.tool.unwrap_or(0) as usize;
                    let (tool_reply, fn_sig_args) = {
                        let tool = &b.p.program.services[svc_idx].tools[tool_idx];
                        let fn_id = tool.function;
                        let sig_id = b.p.program.function(fn_id).signature;
                        let fn_ty = b.p.program.signatures.functions[sig_id.index()].ty;
                        let Some(ft) = fn_ty else {
                            return b.p.refuse(
                                ErrorCode::LowerUnfinished,
                                "actor tool missing signature",
                            );
                        };
                        (tool.reply, b.p.source_type(ft).arguments.clone())
                    };
                    let raw_ret_src = fn_sig_args[fn_sig_args.len() - 1];
                    let desc = b.p.number_text(svc_idx as u64)?;
                    let tool_num = b.p.number_text(tool_idx as u64)?;
                    let mut sim_arg_tys = Vec::with_capacity(args.len().saturating_sub(1));
                    for i in 0..args.len().saturating_sub(1) {
                        sim_arg_tys.push(b.lower_ty(fn_sig_args[i + 2])?);
                    }
                    let raw_ret_ty = b.lower_ty(raw_ret_src)?;
                    let sent = b.p.expr_prim(
                        Prim::Sim(SimOp::Send {
                            descriptor: CoreNatural { digits: desc },
                            tool: CoreNatural { digits: tool_num },
                            arguments: sim_arg_tys,
                            result: raw_ret_ty,
                        }),
                        args,
                    )?;
                    let proj_ty = if is_send {
                        match *b.p.core_ty(result) {
                            Ty::Result { ok, .. } => ok,
                            _ => result,
                        }
                    } else {
                        result
                    };
                    let raw_v = b.p.fresh()?;
                    let sim_err_v = b.p.fresh()?;
                    let rv_e = b.p.expr_var(raw_v.clone())?;
                    let projected = project_actor_reply(b, tool_reply, proj_ty, rv_e)?;
                    let ok_ctor = b.p.copy_text("Ok")?;
                    let err_ctor = b.p.copy_text("Error")?;
                    let ok_body = if is_send {
                        b.p.expr_con(result, ok_ctor.clone(), vec![projected])?
                    } else {
                        projected
                    };
                    let err_body = if is_send {
                        let sev = b.p.expr_var(sim_err_v.clone())?;
                        b.p.expr_con(result, err_ctor.clone(), vec![sev])?
                    } else {
                        let sev = b.p.expr_var(sim_err_v.clone())?;
                        let down_stop = b.p.expr_stop("actor is stopped")?;
                        let fail_stop = b.p.expr_stop("actor handler failed")?;
                        let down_ctor = b.p.copy_text("ServiceDown")?;
                        let fail_ctor = b.p.copy_text("ToolFailed")?;
                        b.p.alloc_expr(Expr::Case {
                            expr: sev,
                            arms: vec![
                                Arm {
                                    ctor: down_ctor,
                                    names: Vec::new(),
                                    body: down_stop,
                                },
                                Arm {
                                    ctor: fail_ctor,
                                    names: Vec::new(),
                                    body: fail_stop,
                                },
                            ],
                        })?
                    };
                    return b.p.alloc_expr(Expr::Case {
                        expr: sent,
                        arms: vec![
                            Arm {
                                ctor: ok_ctor,
                                names: vec![raw_v],
                                body: ok_body,
                            },
                            Arm {
                                ctor: err_ctor,
                                names: vec![sim_err_v],
                                body: err_body,
                            },
                        ],
                    });
                }
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "unknown Actor operation");
                }
            }
        }

        if native == "Mailbox.swap" {
            let (Some(msg_arg), Some(state_arg)) = (r.arguments.first(), r.arguments.get(1)) else {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "missing swap type arguments");
            };
            let msg_ty = b.lower_ty(msg_arg.ty)?;
            let state_ty = b.lower_ty(state_arg.ty)?;
            return b
                .p
                .expr_prim(Prim::Io(IoOp::ProcessSwap(msg_ty, state_ty)), args);
        }
        if let Some(route) = CoreNativeRoute::from_native(native) {
            return lower_native_route(b, r, result, route, args);
        }

        if native == "List.sum" {
            let elem = match *b.p.core_ty(result) {
                Ty::Fn { ret, .. } => ret,
                _ => result,
            };
            return list_sum(b, elem, args[0]);
        }
        if native == "List.zip" {
            let zipped = match *b.p.core_ty(result) {
                Ty::Fn { ret, .. } => ret,
                _ => result,
            };
            let (t0, t1) = match b.p.core_ty(zipped) {
                Ty::List(inner) => match b.p.core_ty(*inner) {
                    Ty::Tuple(parts) if parts.len() == 2 => (parts[0], parts[1]),
                    _ => {
                        return b
                            .p
                            .refuse(ErrorCode::LowerUnfinished, "invalid List.zip result");
                    }
                },
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "invalid List.zip result");
                }
            };
            return b.p.expr_prim(
                Prim::List {
                    ty: t0,
                    op: ListOp::Zip(t1),
                },
                args,
            );
        }
        if native == "List.to_map" {
            let map_ty = match *b.p.core_ty(result) {
                Ty::Fn { ret, .. } => ret,
                _ => result,
            };
            let (k, v) = match *b.p.core_ty(map_ty) {
                Ty::Map { key, value } => (key, value),
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "expected Map result");
                }
            };
            return b.p.expr_prim(
                Prim::Map {
                    key: k,
                    value: v,
                    op: MapOp::Nullary(CoreMapNullaryOp::OfList),
                },
                args,
            );
        }
        if native == "List.to_set" {
            let set_ty = match *b.p.core_ty(result) {
                Ty::Fn { ret, .. } => ret,
                _ => result,
            };
            let elem = match *b.p.core_ty(set_ty) {
                Ty::Set(e) => e,
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "expected Set result");
                }
            };
            return b.p.expr_prim(
                Prim::Set {
                    ty: elem,
                    op: CoreSetOp::OfList,
                },
                args,
            );
        }
        if native.ends_with(".to_text") {
            let recv = if r.operands.is_empty() {
                match b.p.core_ty(result) {
                    Ty::Fn { params, .. } => params[0],
                    _ => result,
                }
            } else {
                b.lower_ty(b.row(r.operands[r.operands.len() - 1]).ty)?
            };
            return lower_error_text(b.p, recv, args[0]);
        }

        let proved = if r.operands.is_empty() {
            Some(row_id)
        } else {
            Some(r.operands[0])
        };
        if native == "to_text" {
            let pr = lower_cps_ability(b, r, SourceAbility::Text, proved)?;
            return lower_to_text(b.p, pr, b.subst, b.owner, b.depth, args[0]);
        }
        if native == "compare" {
            let pr = lower_cps_ability(b, r, SourceAbility::Order, proved)?;
            return lower_compare(b.p, pr, b.subst, b.owner, b.depth, args[0], args[1]);
        }
        if native == "to_json" {
            let pr = lower_cps_ability(b, r, SourceAbility::Json, proved)?;
            return lower_to_json(b.p, pr, b.subst, b.owner, b.depth, args[0]);
        }
        if matches!(
            native,
            "Entry.name"
                | "Entry.kind"
                | "Sqlite.Rows.columns"
                | "Sqlite.Rows.rows"
                | "Process.SpawnOptions.mailbox_capacity"
                | "Process.SpawnOptions.max_heap_bytes"
        ) || mo_def::stdlib_types::StdlibTypeId::by_struct_field(native).is_some()
        {
            let field = r.field.unwrap_or(0);
            let base = b.lower_ty(b.row(r.operands[0]).ty)?;
            return b.cps_field_read(base, args[0], field);
        }
        if !is_builtin_ctor_native(native) {
            return b.p.refuse(
                ErrorCode::LowerUnfinished,
                "this native call is not lowered yet",
            );
        }
    }

    let kind = lower_cps_kind(b, r);
    if matches!(kind, SyntaxKind::Tuple | SyntaxKind::MapEntry) {
        return b.p.expr_tuple(args);
    }
    if let Some(field) = r.field
        && r.operands.len() == 1
        && kind != SyntaxKind::NamedArg
    {
        let base = b.lower_ty(b.row(r.operands[0]).ty)?;
        return b.cps_field_read(base, args[0], field);
    }
    if kind == SyntaxKind::List {
        let elem = match *b.p.core_ty(result) {
            Ty::List(e) => e,
            _ => {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "expected List literal type");
            }
        };
        return b.p.expr_lit_list(elem, args);
    }
    if kind == SyntaxKind::Map {
        let (k, v) = match *b.p.core_ty(result) {
            Ty::Map { key, value } => (key, value),
            _ => {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "expected Map literal type");
            }
        };
        return b.p.expr_lit_map(k, v, args);
    }

    if lower_cps_direct_function(b, r) {
        let Some(sym) = r.symbol else {
            return b
                .p
                .refuse(ErrorCode::LowerUnfinished, "direct function missing symbol");
        };
        let (is_lib, mod_name, fn_name, recv_name) = {
            let scope = &b.p.program.interfaces.scopes[sym.module.index()];
            let s = &scope.symbols[sym.symbol.index()];
            let rn = s.receiver.map(|ri| scope.symbols[ri.index()].name.clone());
            (scope.library, scope.name.clone(), s.name.clone(), rn)
        };
        if is_lib && mod_name.as_deref() == Some("Json") && r.arguments.len() == 1 {
            if recv_name.as_deref() == Some("Json")
                && matches!(fn_name.as_str(), "from_json" | "from_json_strict")
            {
                let empty_path = b.p.expr_text("")?;
                let strict = b.p.expr_bool(fn_name == "from_json_strict")?;
                let pr = lower_cps_ability(b, r, SourceAbility::Json, None)?;
                return lower_from_json(
                    b.p, pr, b.subst, b.owner, b.depth, args[0], empty_path, strict,
                );
            }
            if recv_name.is_none() && matches!(fn_name.as_str(), "decode" | "decode_strict") {
                let input_ty = if r.operands.is_empty() {
                    match b.p.core_ty(result) {
                        Ty::Fn { params, .. } => params[0],
                        _ => result,
                    }
                } else {
                    b.lower_ty(b.row(r.operands[r.operands.len() - 1]).ty)?
                };
                let pr = lower_cps_ability(b, r, SourceAbility::Json, None)?;
                return lower_json_decode_call(
                    b.p,
                    pr,
                    b.subst,
                    b.owner,
                    b.depth,
                    input_ty,
                    args[0],
                    fn_name == "decode_strict",
                );
            }
            if recv_name.is_none() && fn_name == "schema" {
                let text_src = b.p.types_overlay.builtin("Text");
                let text_ty = b.lower_ty(text_src)?;
                let seen = b.p.expr_lit_list(text_ty, Vec::new())?;
                let pr = lower_cps_ability(b, r, SourceAbility::Json, None)?;
                return lower_json_schema(b.p, pr, b.subst, b.owner, b.depth, seen);
            }
        }
        if is_lib
            && mod_name.as_deref() == Some("Sqlite")
            && r.arguments.len() == 1
            && recv_name.is_none()
            && matches!(
                fn_name.as_str(),
                "decode" | "decode_one" | "decode_optional"
            )
        {
            let target_src = r.arguments[0].ty;
            let caller_name = b.meta_name.clone();
            return lower_sqlite_decode_call(
                b.p,
                target_src,
                &r.abilities,
                b.subst,
                b.owner,
                b.depth,
                &caller_name,
                &fn_name,
                args[0],
            );
        }

        if is_lib && mod_name.as_deref() == Some("Network") && fn_name == "fake_scripted" {
            let Some(helper_idx) = b.p.program.interfaces.scopes[sym.module.index()]
                .find_symbol_index(b"encode_scripts")
            else {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "missing Network helper symbol");
            };
            let helper_sym = mo_check::SymRef::new(sym.module, helper_idx);
            let helper_inst = lower_instance(b.p, helper_sym, &[], None, &[], b.owner, b.depth)?;
            let helper_fn = b.p.instances[helper_inst].fun.name.clone();
            let io_prim = Prim::Io(IoOp::Nullary(CoreIoNullaryOp::NetworkFakeScripted));
            if r.operands.is_empty() {
                let param_ty = match b.p.core_ty(result) {
                    Ty::Fn { params, .. } if params.len() == 1 => params[0],
                    _ => {
                        return b.p.refuse(
                            ErrorCode::LowerUnfinished,
                            "expected unary function type for Network spec operation",
                        );
                    }
                };
                let p_name = b.p.fresh()?;
                let pv = b.p.expr_var(p_name.clone())?;
                let encoded = b.p.expr_call(helper_fn, vec![pv])?;
                let body = b.p.expr_prim(io_prim, vec![encoded])?;
                return b.p.alloc_expr(Expr::Lam {
                    params: vec![mo_core::Param {
                        name: p_name,
                        ty: param_ty,
                    }],
                    body,
                });
            }
            let arg_expr = args[args.len() - 1];
            let encoded = b.p.expr_call(helper_fn, vec![arg_expr])?;
            return b.p.expr_prim(io_prim, vec![encoded]);
        }
        let next_depth = b.depth + u32::from(!r.arguments.is_empty());
        let inst = lower_instance(
            b.p,
            sym,
            &r.arguments,
            b.subst,
            &r.abilities,
            b.owner,
            next_depth,
        )?;
        let fname = b.p.instances[inst].fun.name.clone();
        return b.p.expr_call(fname, args);
    }

    if kind == SyntaxKind::RecordUpdate {
        let result = b.lower_ty(r.ty)?;
        let ctors = lower_ctors(b.p, result)?;
        if ctors.len() != 1 || args.is_empty() {
            return b.p.refuse(
                ErrorCode::LowerUnfinished,
                "record update without one constructor",
            );
        }
        let ctor = &ctors[0];
        let mut updates = vec![None; ctor.fields.len()];
        for (i, &arg_e) in args.iter().enumerate().skip(1) {
            let op_row = b.row(r.operands[i]);
            let slot = op_row.field.unwrap_or((i - 1) as u32) as usize;
            if slot < updates.len() {
                updates[slot] = Some(arg_e);
            }
        }
        let mut names = Vec::with_capacity(ctor.fields.len());
        let mut con_args = Vec::with_capacity(ctor.fields.len());
        for update in &updates {
            let name = b.p.fresh()?;
            names.push(name.clone());
            con_args.push(match update {
                Some(v) => *v,
                None => b.p.expr_var(name)?,
            });
        }
        let rebuilt = b.p.expr_con(result, ctor.name.clone(), con_args)?;
        return b.p.alloc_expr(Expr::Case {
            expr: args[0],
            arms: vec![Arm {
                ctor: ctor.name.clone(),
                names,
                body: rebuilt,
            }],
        });
    }

    let is_user_ctor = r.symbol.is_some_and(|s| {
        let dk = b.p.program.interfaces.symbol(s).decl_kind;
        dk != SyntaxKind::Const && dk != SyntaxKind::Fn
    });
    let is_builtin_ctor = r.native.as_deref().is_some_and(|n| !n.contains('.'));
    if is_user_ctor || is_builtin_ctor {
        let ctor_name = match r.symbol {
            Some(s) => b.p.copy_text(&b.p.program.interfaces.symbol(s).name)?,
            None => b.p.copy_text(r.native.as_deref().unwrap_or(""))?,
        };
        let mut ordered = vec![UNSET_EXPR; args.len()];
        for (i, &arg_e) in args.iter().enumerate() {
            let op_row = b.row(r.operands[i]);
            let slot = if lower_cps_kind(b, op_row) == SyntaxKind::NamedArg {
                op_row.field.unwrap_or(i as u32) as usize
            } else {
                i
            };
            ordered[slot] = arg_e;
        }
        return b.p.expr_con(result, ctor_name, ordered);
    }

    if kind == SyntaxKind::Call {
        let func = args[0];
        let call_args = args[1..].to_vec();
        b.p.charge_alloc(call_args.len(), 8, 8)?;
        return b.p.alloc_expr(Expr::App {
            func,
            args: call_args,
        });
    }

    b.p.refuse(
        ErrorCode::LowerUnfinished,
        "this checked operation is not lowered yet",
    )
}

fn lower_native_route(
    b: &mut BodyLowerer<'_, '_>,
    r: &CheckedExpression,
    result: TyId,
    route: CoreNativeRoute,
    args: Vec<ExprId>,
) -> LowerResult<ExprId> {
    let prim = match route {
        CoreNativeRoute::Int(op) => Prim::Int(op),
        CoreNativeRoute::Big(op) => Prim::Big(op),
        CoreNativeRoute::Byte(op) => Prim::Byte(op),
        CoreNativeRoute::Dec(op) => Prim::Dec(op),
        CoreNativeRoute::Float(op) => Prim::Float(op),
        CoreNativeRoute::Char(op) => Prim::Char(op),
        CoreNativeRoute::Text(op) => Prim::Text(op),
        CoreNativeRoute::Bytes(op) => Prim::Bytes(op),
        CoreNativeRoute::Unicode(op) => Prim::Unicode16(op),
        CoreNativeRoute::Crypto(op) => Prim::Crypto(op),
        CoreNativeRoute::Regex(op) => Prim::Regex(op),
        CoreNativeRoute::Compress(op) => Prim::Compress(op),
        CoreNativeRoute::Tz(op) => Prim::Tz(op),
        CoreNativeRoute::Json(op) => Prim::Json(op),
        CoreNativeRoute::Range(op) => Prim::Range(op),
        CoreNativeRoute::Time(op) => Prim::Time(op),
        CoreNativeRoute::IoNullary(op) => Prim::Io(IoOp::Nullary(op)),
        CoreNativeRoute::IoFiles(op, ro) => Prim::Io(match op {
            CoreFilesOp::ReadText => IoOp::ReadText { ro },
            CoreFilesOp::ReadBytes => IoOp::ReadBytes { ro },
            CoreFilesOp::List => IoOp::List { ro },
            CoreFilesOp::Entries => IoOp::Entries { ro },
            CoreFilesOp::Exists => IoOp::Exists { ro },
            CoreFilesOp::Within => IoOp::Within { ro },
        }),
        CoreNativeRoute::Process(op) => {
            let Some(arg) = r.arguments.first() else {
                return b
                    .p
                    .refuse(ErrorCode::LowerUnfinished, "missing process message type");
            };
            let ty = b.lower_ty(arg.ty)?;
            Prim::Io(IoOp::Process(op, ty))
        }
        CoreNativeRoute::List(lop) => {
            let recv = receiver_ty_for_collection(b, r, result, false)?;
            let elem = match *b.p.core_ty(recv) {
                Ty::List(e) => e,
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "expected List receiver");
                }
            };
            Prim::List {
                ty: elem,
                op: ListOp::Nullary(lop),
            }
        }
        CoreNativeRoute::Map(mop) => {
            let recv = receiver_ty_for_collection(b, r, result, false)?;
            let (k, v) = match *b.p.core_ty(recv) {
                Ty::Map { key, value } => (key, value),
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "expected Map receiver");
                }
            };
            Prim::Map {
                key: k,
                value: v,
                op: MapOp::Nullary(mop),
            }
        }
        CoreNativeRoute::Set(sop) => {
            let recv = receiver_ty_for_collection(b, r, result, true)?;
            let elem = match *b.p.core_ty(recv) {
                Ty::Set(e) => e,
                _ => {
                    return b
                        .p
                        .refuse(ErrorCode::LowerUnfinished, "expected Set receiver");
                }
            };
            Prim::Set { ty: elem, op: sop }
        }
    };
    b.p.expr_prim(prim, args)
}

fn is_builtin_ctor_native(native: &str) -> bool {
    mo_check::BUILTIN_CASES
        .iter()
        .any(|case| case.name == native)
}
