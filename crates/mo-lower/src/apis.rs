//! HTTP `api` block lowering (OpenAPI 3.1.0, per-route handlers, dispatch, CORS, static file
//! test dispatch, wire adapter, background jobs) and `ApiTest.send` / `ApiTest.run_job`
//! (`src/lower/apis.c` parity).

use mo_check::{
    ApiAuthMode, ApiJobReplyKind, ApiMethod, ApiParamKind, ApiReplyKind, CheckedApi, CheckedApiJob,
    CheckedApiMcp, CheckedApiMcpTool, CheckedApiMcpToolKind, CheckedApiParam, CheckedApiRoute,
    CheckedApiWrap, ModuleId, ProofId, ServiceReply, SourceType, SourceTypeKind, SymRef, TypeId,
    TypeOwner,
};
use mo_core::{
    Arm, CoreInteger, CoreNatural, Expr, ExprId, FnKind, IoOp, ListOp, Lit, Param, Prim, SimOp,
    TyId,
};
use mo_def::ErrorCode;
use mo_def::core_ops::{CoreIoNullaryOp, CoreListNullaryOp, CoreTextOp};
use mo_syntax::{NodeId, SyntaxKind};

use crate::abilities::{lower_from_json, lower_json_decode_call, lower_json_schema, lower_to_json};
use crate::context::{LowerResult, Lowering};
use crate::scalar::lower_to_text;
use crate::types::{lower_ctors, lower_instance, lower_type};

fn lib_module(p: &mut Lowering<'_>, mod_name: &str) -> LowerResult<ModuleId> {
    for i in 0..p.program.interfaces.scopes.len() {
        p.work(1)?;
        let scope = &p.program.interfaces.scopes[i];
        if scope.library && scope.name.as_deref() == Some(mod_name) {
            return Ok(ModuleId(i as u32));
        }
    }
    p.refuse(
        ErrorCode::LowerUnfinished,
        "api lowering needs the standard library",
    )
}

pub(crate) fn lib_data_source(
    p: &mut Lowering<'_>,
    mod_name: &str,
    type_name: &str,
) -> LowerResult<TypeId> {
    let mid = lib_module(p, mod_name)?;
    let Some(sidx) =
        p.program.interfaces.scopes[mid.index()].find_symbol_index(type_name.as_bytes())
    else {
        return p.refuse(
            ErrorCode::LowerUnfinished,
            "api lowering needs the standard library",
        );
    };
    let sym = SymRef::new(mid, sidx);
    for d in &p.program.signatures.data {
        p.work(1)?;
        if p.source_type(d.ty).owner == TypeOwner::Source(sym) {
            return Ok(d.ty);
        }
    }
    p.refuse(
        ErrorCode::LowerUnfinished,
        "api lowering needs the standard library",
    )
}

fn lib_call(
    p: &mut Lowering<'_>,
    mod_name: &str,
    fn_name: &str,
    args: Vec<ExprId>,
) -> LowerResult<ExprId> {
    let mid = lib_module(p, mod_name)?;
    let Some(sidx) = p.program.interfaces.scopes[mid.index()].find_symbol_index(fn_name.as_bytes())
    else {
        return p.refuse(
            ErrorCode::LowerUnfinished,
            "api lowering needs the standard library",
        );
    };
    let sym = SymRef::new(mid, sidx);
    let inst = lower_instance(p, sym, &[], None, &[], sym.module, 0)?;
    let fname = p.instances[inst].fun.name.clone();
    p.expr_call(fname, args)
}

fn api_call(p: &mut Lowering<'_>, fn_name: &str, args: Vec<ExprId>) -> LowerResult<ExprId> {
    lib_call(p, "Api", fn_name, args)
}

fn builtin_ty(p: &mut Lowering<'_>, name: &str) -> LowerResult<TyId> {
    let src = p.types_overlay.alloc(SourceType {
        kind: SourceTypeKind::Named,
        name: name.to_string(),
        module: None,
        owner: TypeOwner::None,
        arguments: Vec::new(),
        height: 0,
        param_index: None,
        parameters: 0,
    });
    lower_type(p, src, None)
}

fn json_obj(
    p: &mut Lowering<'_>,
    json_ty: TyId,
    pairs: Vec<(&str, ExprId)>,
) -> LowerResult<ExprId> {
    let text_ty = builtin_ty(p, "Text")?;
    let mut flat = Vec::with_capacity(pairs.len() * 2);
    for (k, v) in pairs {
        flat.push(p.expr_text(k)?);
        flat.push(v);
    }
    let map_lit = p.expr_lit_map(text_ty, json_ty, flat)?;
    let ctor = p.copy_text("Object")?;
    p.expr_con(json_ty, ctor, vec![map_lit])
}

fn json_obj_owned(
    p: &mut Lowering<'_>,
    json_ty: TyId,
    pairs: Vec<(String, ExprId)>,
) -> LowerResult<ExprId> {
    let text_ty = builtin_ty(p, "Text")?;
    let mut flat = Vec::with_capacity(pairs.len() * 2);
    for (k, v) in pairs {
        flat.push(p.expr_text(&k)?);
        flat.push(v);
    }
    let map_lit = p.expr_lit_map(text_ty, json_ty, flat)?;
    let ctor = p.copy_text("Object")?;
    p.expr_con(json_ty, ctor, vec![map_lit])
}

fn json_arr(p: &mut Lowering<'_>, json_ty: TyId, items: Vec<ExprId>) -> LowerResult<ExprId> {
    let list_lit = p.expr_lit_list(json_ty, items)?;
    let ctor = p.copy_text("Array")?;
    p.expr_con(json_ty, ctor, vec![list_lit])
}

fn json_str(p: &mut Lowering<'_>, json_ty: TyId, s: &str) -> LowerResult<ExprId> {
    let t = p.expr_text(s)?;
    let ctor = p.copy_text("String")?;
    p.expr_con(json_ty, ctor, vec![t])
}

fn json_bool(p: &mut Lowering<'_>, json_ty: TyId, b: bool) -> LowerResult<ExprId> {
    let v = p.expr_bool(b)?;
    let ctor = p.copy_text("Boolean")?;
    p.expr_con(json_ty, ctor, vec![v])
}

const fn method_upper(m: ApiMethod) -> &'static str {
    match m {
        ApiMethod::Get => "GET",
        ApiMethod::Post => "POST",
        ApiMethod::Put => "PUT",
        ApiMethod::Patch => "PATCH",
        ApiMethod::Delete => "DELETE",
    }
}

const fn method_lower(m: ApiMethod) -> &'static str {
    match m {
        ApiMethod::Get => "get",
        ApiMethod::Post => "post",
        ApiMethod::Put => "put",
        ApiMethod::Patch => "patch",
        ApiMethod::Delete => "delete",
    }
}

fn openapi_path_template(p: &mut Lowering<'_>, path: &str) -> LowerResult<String> {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b':' && (i == 0 || bytes[i - 1] == b'/') {
            out.push('{');
            i += 1;
            while i < bytes.len() && bytes[i] != b'/' {
                out.push(char::from(bytes[i]));
                i += 1;
            }
            out.push('}');
        } else {
            out.push(char::from(bytes[i]));
            i += 1;
        }
    }
    p.charge_alloc(out.len() + 1, 1, 1)?;
    Ok(out)
}

fn fn_doc_summary(p: &mut Lowering<'_>, module: ModuleId, fn_decl: NodeId) -> LowerResult<String> {
    let tree = p.module_tree(module);
    let leading = &tree.node(fn_decl).leading;
    let mut out = String::new();
    let mut first = true;
    for &cid in leading {
        let c = tree.comment(cid);
        if !c.documentation {
            continue;
        }
        let raw = tree.comment_text(cid);
        let mut start = 2usize.min(raw.len());
        if start < raw.len() && raw[start] == b' ' {
            start += 1;
        }
        if !first {
            out.push(' ');
        }
        out.push_str(&String::from_utf8_lossy(&raw[start..]));
        first = false;
    }
    if !out.is_empty() {
        p.charge_alloc(out.len() + 1, 1, 1)?;
    }
    Ok(out)
}

fn scalar_openapi_schema(p: &mut Lowering<'_>, ty_id: TypeId) -> LowerResult<ExprId> {
    let name = p.source_type(ty_id).name.clone();
    match name.as_str() {
        "Int" => {
            let s = p.expr_text("integer")?;
            lib_call(p, "Json", "schema_type", vec![s])
        }
        "Byte" => lib_call(p, "Json", "schema_byte", Vec::new()),
        "Float" => {
            let s = p.expr_text("number")?;
            lib_call(p, "Json", "schema_type", vec![s])
        }
        "Bool" => {
            let s = p.expr_text("boolean")?;
            lib_call(p, "Json", "schema_type", vec![s])
        }
        "Decimal" | "BigInt" => {
            let s1 = p.expr_text("string")?;
            let s2 = p.expr_text(if name == "Decimal" {
                "decimal"
            } else {
                "bigint"
            })?;
            lib_call(p, "Json", "schema_format", vec![s1, s2])
        }
        _ => {
            let s = p.expr_text("string")?;
            lib_call(p, "Json", "schema_type", vec![s])
        }
    }
}

fn empty_text_list(p: &mut Lowering<'_>) -> LowerResult<ExprId> {
    let text_ty = builtin_ty(p, "Text")?;
    p.expr_lit_list(text_ty, Vec::new())
}

fn collect_status_codes(
    p: &Lowering<'_>,
    api: &CheckedApi,
    err_ty: Option<TypeId>,
    codes: &mut Vec<u16>,
) {
    let Some(et) = err_ty else {
        return;
    };
    let Some(en) = p.source_type(et).owner.as_source() else {
        return;
    };
    if p.program.interfaces.symbol(en).decl_kind != SyntaxKind::Enum {
        return;
    }
    for st in &api.statuses {
        if st.error_enum == en && !codes.contains(&st.status_code) {
            codes.push(st.status_code);
        }
    }
}

fn build_route_operation_json(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    route: &CheckedApiRoute,
    json_ty: TyId,
) -> LowerResult<ExprId> {
    let mut fields: Vec<(String, ExprId)> = Vec::new();
    let fn_sym = p.program.function(route.function).symbol;
    let (fn_name, fn_mod, fn_decl) = {
        let s = p.program.interfaces.symbol(fn_sym);
        (s.name.clone(), s.module, s.declaration)
    };
    fields.push(("operationId".to_string(), json_str(p, json_ty, &fn_name)?));

    let summary = fn_doc_summary(p, fn_mod, fn_decl)?;
    if !summary.is_empty() {
        fields.push(("summary".to_string(), json_str(p, json_ty, &summary)?));
    }

    if route.auth_mode == ApiAuthMode::Required {
        let sv = json_arr(p, json_ty, Vec::new())?;
        let sec_item = json_obj(p, json_ty, vec![("bearerAuth", sv)])?;
        fields.push((
            "security".to_string(),
            json_arr(p, json_ty, vec![sec_item])?,
        ));
    }

    let mut oa_params = Vec::new();
    let mut body_param = None;
    for pm in &route.params {
        match pm.kind {
            ApiParamKind::Path | ApiParamKind::QueryRequired | ApiParamKind::QueryOptional => {
                let in_path = pm.kind == ApiParamKind::Path;
                let reqd = pm.kind != ApiParamKind::QueryOptional;
                let st = if pm.kind == ApiParamKind::QueryOptional {
                    p.source_type(pm.ty).arguments[0]
                } else {
                    pm.ty
                };
                let n_v = json_str(p, json_ty, &pm.name)?;
                let in_v = json_str(p, json_ty, if in_path { "path" } else { "query" })?;
                let req_v = json_bool(p, json_ty, reqd)?;
                let sch_v = scalar_openapi_schema(p, st)?;
                let p_obj = json_obj(
                    p,
                    json_ty,
                    vec![
                        ("name", n_v),
                        ("in", in_v),
                        ("required", req_v),
                        ("schema", sch_v),
                    ],
                )?;
                oa_params.push(p_obj);
            }
            ApiParamKind::Body => body_param = Some(pm),
            ApiParamKind::Auth
            | ApiParamKind::AuthOptional
            | ApiParamKind::Request
            | ApiParamKind::SqliteDb
            | ApiParamKind::Actor
            | ApiParamKind::Capability
            | ApiParamKind::McpArg => {}
        }
    }
    let has_oa_params = !oa_params.is_empty();
    if has_oa_params {
        fields.push(("parameters".to_string(), json_arr(p, json_ty, oa_params)?));
    }

    if let Some(bp) = body_param
        && let Some(bjson) = bp.json
    {
        let seen = empty_text_list(p)?;
        let sv = lower_json_schema(p, bjson, None, api.module, 0, seen)?;
        let ctv = json_obj(p, json_ty, vec![("schema", sv)])?;
        let content = json_obj(p, json_ty, vec![("application/json", ctv)])?;
        let req_true = json_bool(p, json_ty, true)?;
        let req_body = json_obj(
            p,
            json_ty,
            vec![("required", req_true), ("content", content)],
        )?;
        fields.push(("requestBody".to_string(), req_body));
    }

    let mut err_codes = Vec::new();
    if route.auth_mode == ApiAuthMode::Required
        && let Some(ref auth) = api.auth
    {
        collect_status_codes(p, api, Some(auth.error_type), &mut err_codes);
    }
    collect_status_codes(p, api, route.error_type, &mut err_codes);

    let has_422 = (has_oa_params || body_param.is_some()) && !err_codes.contains(&422);
    let is_204 = matches!(route.reply, ApiReplyKind::Unit | ApiReplyKind::ResultUnit);

    let mut resp_pairs: Vec<(String, ExprId)> = Vec::new();
    let ok_code = if is_204 { "204" } else { "200" }.to_string();
    let ok_val = if let Some(ok_json) = route.ok_json {
        let seen = empty_text_list(p)?;
        let sv = lower_json_schema(p, ok_json, None, api.module, 0, seen)?;
        let ctv = json_obj(p, json_ty, vec![("schema", sv)])?;
        let content = json_obj(p, json_ty, vec![("application/json", ctv)])?;
        let ok_desc = json_str(p, json_ty, "OK")?;
        json_obj(
            p,
            json_ty,
            vec![("description", ok_desc), ("content", content)],
        )?
    } else {
        let desc = if is_204 { "No Content" } else { "OK" };
        let desc_v = json_str(p, json_ty, desc)?;
        json_obj(p, json_ty, vec![("description", desc_v)])?
    };
    resp_pairs.push((ok_code, ok_val));

    if has_422 {
        let val_desc = json_str(p, json_ty, "Validation Error")?;
        let v = json_obj(p, json_ty, vec![("description", val_desc)])?;
        resp_pairs.push(("422".to_string(), v));
    }

    for sc in err_codes {
        if (is_204 && sc == 204) || (!is_204 && sc == 200) {
            continue;
        }
        let err_desc = json_str(p, json_ty, "Application Error")?;
        let v = json_obj(p, json_ty, vec![("description", err_desc)])?;
        resp_pairs.push((sc.to_string(), v));
    }

    let responses = json_obj_owned(p, json_ty, resp_pairs)?;
    fields.push(("responses".to_string(), responses));

    json_obj_owned(p, json_ty, fields)
}

pub(crate) fn new_generated_fn(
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

fn emit_openapi_fn(p: &mut Lowering<'_>, api: &CheckedApi) -> LowerResult<usize> {
    let text_ty = builtin_ty(p, "Text")?;
    let json_src = lib_data_source(p, "Json", "Json")?;
    let json_ty = lower_type(p, json_src, None)?;
    let fn_idx = new_generated_fn(p, api.module, ".%api.openapi", Vec::new(), text_ty)?;

    let mut oa_paths = Vec::with_capacity(api.routes.len());
    for r in &api.routes {
        oa_paths.push(openapi_path_template(p, &r.path)?);
    }

    let mut done = vec![false; api.routes.len()];
    let mut path_pairs = Vec::new();
    for i in 0..api.routes.len() {
        if done[i] {
            continue;
        }
        let mut method_pairs = Vec::new();
        for j in i..api.routes.len() {
            if oa_paths[i] != oa_paths[j] {
                continue;
            }
            done[j] = true;
            let op = build_route_operation_json(p, api, &api.routes[j], json_ty)?;
            method_pairs.push((method_lower(api.routes[j].method).to_string(), op));
        }
        let obj = json_obj_owned(p, json_ty, method_pairs)?;
        path_pairs.push((oa_paths[i].clone(), obj));
    }

    let mod_name = p.module_name(api.module).to_string();
    let title_v = json_str(p, json_ty, &mod_name)?;
    let ver_v = json_str(p, json_ty, "0.1.0")?;
    let info = json_obj(p, json_ty, vec![("title", title_v), ("version", ver_v)])?;
    let paths_obj = json_obj_owned(p, json_ty, path_pairs)?;
    let mut top = vec![
        ("openapi".to_string(), json_str(p, json_ty, "3.1.0")?),
        ("info".to_string(), info),
        ("paths".to_string(), paths_obj),
    ];
    if api.auth.is_some() {
        let http_v = json_str(p, json_ty, "http")?;
        let bearer_v = json_str(p, json_ty, "bearer")?;
        let bearer = json_obj(p, json_ty, vec![("type", http_v), ("scheme", bearer_v)])?;
        let schemes = json_obj(p, json_ty, vec![("bearerAuth", bearer)])?;
        let comps = json_obj(p, json_ty, vec![("securitySchemes", schemes)])?;
        top.push(("components".to_string(), comps));
    }
    let doc = json_obj_owned(p, json_ty, top)?;
    let body = api_call(p, "render_json", vec![doc])?;
    p.instances[fn_idx].fun.body = body;
    p.instances[fn_idx].body_set = true;
    Ok(fn_idx)
}

#[derive(Clone)]
struct DispatchEnv {
    openapi_fn_name: String,
    mcp_fn_names: Vec<String>,
    req_ty: TyId,
    res_ty: TyId,
    text_ty: TyId,
    bytes_ty: TyId,
    req_var: String,
    req_method: String,
    req_path: String,
    req_body: String,
    cap_vars: Vec<String>,
    actor_vars: Vec<String>,
}

fn encode_domain_error(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    err_src: TypeId,
    err_json: Option<ProofId>,
    err_expr: ExprId,
) -> LowerResult<ExprId> {
    let err_ty = lower_type(p, err_src, None)?;
    if err_ty == env.res_ty {
        return Ok(err_expr);
    }
    let Some(en) = p.source_type(err_src).owner.as_source() else {
        return p.refuse(
            ErrorCode::LowerUnfinished,
            "domain error missing enum owner",
        );
    };
    let Some(ej) = err_json else {
        return p.refuse(
            ErrorCode::LowerUnfinished,
            "domain error missing Json proof",
        );
    };
    let ev = p.fresh()?;
    let ctors = lower_ctors(p, err_ty)?;
    let mut arms = Vec::with_capacity(ctors.len());
    for ctor in &ctors {
        let mut names = Vec::with_capacity(ctor.fields.len());
        for _ in 0..ctor.fields.len() {
            names.push(p.fresh()?);
        }
        let mut status_code = 500u16;
        for st in &api.statuses {
            if st.error_enum == en && p.program.interfaces.symbol(st.variant).name == ctor.name {
                status_code = st.status_code;
                break;
            }
        }
        let code_expr = p.expr_int(u64::from(status_code))?;
        arms.push(Arm {
            ctor: ctor.name.clone(),
            names,
            body: code_expr,
        });
    }
    let ev1 = p.expr_var(ev.clone())?;
    let match_e = p.alloc_expr(Expr::Case { expr: ev1, arms })?;
    let ev2 = p.expr_var(ev.clone())?;
    let json_val = lower_to_json(p, ej, None, api.module, 0, ev2)?;
    let resp = api_call(p, "domain_error_response", vec![match_e, json_val])?;
    p.expr_let(ev, err_expr, resp)
}

fn scalar_suffix(p: &Lowering<'_>, ty_id: TypeId) -> &'static str {
    match p.source_type(ty_id).name.as_str() {
        "Int" => "int",
        "Byte" => "byte",
        "BigInt" => "bigint",
        "Decimal" => "decimal",
        "Float" => "float",
        "Bool" => "bool",
        _ => "text",
    }
}

fn unwrap_or_return_response(
    p: &mut Lowering<'_>,
    result_expr: ExprId,
    ok_var: String,
    cont: ExprId,
) -> LowerResult<ExprId> {
    let err_res = p.fresh()?;
    let err_v = p.expr_var(err_res.clone())?;
    let ok_ctor = p.copy_text("Ok")?;
    let err_ctor = p.copy_text("Error")?;
    p.alloc_expr(Expr::Case {
        expr: result_expr,
        arms: vec![
            Arm {
                ctor: ok_ctor,
                names: vec![ok_var],
                body: cont,
            },
            Arm {
                ctor: err_ctor,
                names: vec![err_res],
                body: err_v,
            },
        ],
    })
}

fn invoke_route_handler(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    route: &CheckedApiRoute,
    arg_vars: &[String],
) -> LowerResult<ExprId> {
    let fn_sym = p.program.function(route.function).symbol;
    let fn_inst = lower_instance(p, fn_sym, &[], None, &[], fn_sym.module, 0)?;
    let fname = p.instances[fn_inst].fun.name.clone();
    let mut args = Vec::with_capacity(arg_vars.len());
    for av in arg_vars {
        args.push(p.expr_var(av.clone())?);
    }
    let call = p.expr_call(fname, args)?;

    match route.reply {
        ApiReplyKind::Response => Ok(call),
        ApiReplyKind::Unit => {
            let tmp = p.fresh()?;
            let nc = api_call(p, "no_content", Vec::new())?;
            p.expr_let(tmp, call, nc)
        }
        ApiReplyKind::Json => {
            let Some(ok_json) = route.ok_json else {
                return p.refuse(ErrorCode::LowerUnfinished, "Json route missing proof");
            };
            let v = p.fresh()?;
            let vv = p.expr_var(v.clone())?;
            let j = lower_to_json(p, ok_json, None, api.module, 0, vv)?;
            let code = p.expr_int(200)?;
            let resp = api_call(p, "encoded_json_response", vec![code, j])?;
            p.expr_let(v, call, resp)
        }
        ApiReplyKind::ResultResponse | ApiReplyKind::ResultUnit | ApiReplyKind::ResultJson => {
            let ok_v = p.fresh()?;
            let err_v = p.fresh()?;
            let ok_body = match route.reply {
                ApiReplyKind::ResultResponse => p.expr_var(ok_v.clone())?,
                ApiReplyKind::ResultUnit => api_call(p, "no_content", Vec::new())?,
                ApiReplyKind::ResultJson => {
                    let Some(ok_json) = route.ok_json else {
                        return p
                            .refuse(ErrorCode::LowerUnfinished, "ResultJson route missing proof");
                    };
                    let ov = p.expr_var(ok_v.clone())?;
                    let j = lower_to_json(p, ok_json, None, api.module, 0, ov)?;
                    let code = p.expr_int(200)?;
                    api_call(p, "encoded_json_response", vec![code, j])?
                }
                _ => p.expr_var(ok_v.clone())?,
            };
            let Some(err_ty) = route.error_type else {
                return p.refuse(
                    ErrorCode::LowerUnfinished,
                    "Result route missing error_type",
                );
            };
            let ev = p.expr_var(err_v.clone())?;
            let err_body = encode_domain_error(p, api, env, err_ty, route.error_json, ev)?;
            let ok_ctor = p.copy_text("Ok")?;
            let err_ctor = p.copy_text("Error")?;
            p.alloc_expr(Expr::Case {
                expr: call,
                arms: vec![
                    Arm {
                        ctor: ok_ctor,
                        names: vec![ok_v],
                        body: ok_body,
                    },
                    Arm {
                        ctor: err_ctor,
                        names: vec![err_v],
                        body: err_body,
                    },
                ],
            })
        }
    }
}

/// Iteratively binds route parameters from innermost handler call outward (zero recursion).
fn bind_route_params(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    route: &CheckedApiRoute,
    captured_var: &str,
    auth_var: &str,
    db_vars: &[String],
) -> LowerResult<ExprId> {
    let mut arg_vars = Vec::with_capacity(route.params.len());
    for pm in &route.params {
        let v = match pm.kind {
            ApiParamKind::Auth | ApiParamKind::AuthOptional => auth_var.to_string(),
            ApiParamKind::Request => env.req_var.clone(),
            ApiParamKind::SqliteDb => db_vars[pm.index as usize].clone(),
            ApiParamKind::Actor => env.actor_vars[pm.index as usize].clone(),
            ApiParamKind::Capability => env.cap_vars[pm.index as usize].clone(),
            ApiParamKind::Path
            | ApiParamKind::QueryRequired
            | ApiParamKind::QueryOptional
            | ApiParamKind::Body
            | ApiParamKind::McpArg => p.fresh()?,
        };
        arg_vars.push(v);
    }

    let mut expr = invoke_route_handler(p, api, env, route, &arg_vars)?;

    for (idx, pm) in route.params.iter().enumerate().rev() {
        let val_var = arg_vars[idx].clone();
        match pm.kind {
            ApiParamKind::Auth
            | ApiParamKind::AuthOptional
            | ApiParamKind::Request
            | ApiParamKind::SqliteDb
            | ApiParamKind::Actor
            | ApiParamKind::Capability
            | ApiParamKind::McpArg => {}
            ApiParamKind::Path => {
                let cv = p.expr_var(captured_var.to_string())?;
                let idx_e = p.expr_int(u64::from(pm.index))?;
                let opt_seg = p.expr_prim(
                    Prim::List {
                        ty: env.text_ty,
                        op: ListOp::Nullary(CoreListNullaryOp::Get),
                    },
                    vec![cv, idx_e],
                )?;
                let stop = p.expr_stop("unreachable matched path segment")?;
                let raw_seg = p.fresh()?;
                let helper = format!("parse_path_{}", scalar_suffix(p, pm.ty));
                let rsv = p.expr_var(raw_seg.clone())?;
                let pname = p.expr_text(&pm.name)?;
                let parsed = api_call(p, &helper, vec![rsv, pname])?;
                let some_body = unwrap_or_return_response(p, parsed, val_var, expr)?;
                let none_ctor = p.copy_text("None")?;
                let some_ctor = p.copy_text("Some")?;
                expr = p.alloc_expr(Expr::Case {
                    expr: opt_seg,
                    arms: vec![
                        Arm {
                            ctor: none_ctor,
                            names: Vec::new(),
                            body: stop,
                        },
                        Arm {
                            ctor: some_ctor,
                            names: vec![raw_seg],
                            body: some_body,
                        },
                    ],
                })?;
            }
            ApiParamKind::QueryRequired => {
                let helper = format!("require_query_{}", scalar_suffix(p, pm.ty));
                let rv = p.expr_var(env.req_var.clone())?;
                let pname = p.expr_text(&pm.name)?;
                let parsed = api_call(p, &helper, vec![rv, pname])?;
                expr = unwrap_or_return_response(p, parsed, val_var, expr)?;
            }
            ApiParamKind::QueryOptional => {
                let inner_ty = p.source_type(pm.ty).arguments[0];
                let helper = format!("optional_query_{}", scalar_suffix(p, inner_ty));
                let rv = p.expr_var(env.req_var.clone())?;
                let pname = p.expr_text(&pm.name)?;
                let parsed = api_call(p, &helper, vec![rv, pname])?;
                expr = unwrap_or_return_response(p, parsed, val_var, expr)?;
            }
            ApiParamKind::Body => {
                let Some(bjson) = pm.json else {
                    return p.refuse(ErrorCode::LowerUnfinished, "body param missing Json proof");
                };
                let rbv = p.expr_var(env.req_body.clone())?;
                let decoded =
                    lower_json_decode_call(p, bjson, None, api.module, 0, env.bytes_ty, rbv, true)?;
                let err_var = p.fresh()?;
                let ev = p.expr_var(err_var.clone())?;
                let err_body = api_call(p, "body_decode_error", vec![ev])?;
                let ok_ctor = p.copy_text("Ok")?;
                let err_ctor = p.copy_text("Error")?;
                expr = p.alloc_expr(Expr::Case {
                    expr: decoded,
                    arms: vec![
                        Arm {
                            ctor: ok_ctor,
                            names: vec![val_var],
                            body: expr,
                        },
                        Arm {
                            ctor: err_ctor,
                            names: vec![err_var],
                            body: err_body,
                        },
                    ],
                })?;
            }
        }
    }
    Ok(expr)
}

fn run_with_auth_and_dbs<F>(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    auth_mode: ApiAuthMode,
    params: &[CheckedApiParam],
    mut make_inner: F,
) -> LowerResult<ExprId>
where
    F: FnMut(&mut Lowering<'_>, &str, &[String]) -> LowerResult<ExprId>,
{
    let mut need_db = vec![false; api.sqlites.len()];
    if auth_mode != ApiAuthMode::None
        && let Some(ref auth) = api.auth
    {
        for pm in &auth.params {
            if pm.kind == ApiParamKind::SqliteDb {
                need_db[pm.index as usize] = true;
            }
        }
    }
    for pm in params {
        if pm.kind == ApiParamKind::SqliteDb {
            need_db[pm.index as usize] = true;
        }
    }

    let mut db_vars = vec![String::new(); api.sqlites.len()];
    for s in 0..api.sqlites.len() {
        if need_db[s] {
            db_vars[s] = p.fresh()?;
        }
    }
    let auth_var = if auth_mode != ApiAuthMode::None {
        p.fresh()?
    } else {
        String::new()
    };

    let mut inner = make_inner(p, &auth_var, &db_vars)?;

    if auth_mode != ApiAuthMode::None
        && let Some(ref auth) = api.auth
    {
        let afn_sym = p.program.function(auth.function).symbol;
        let afn_inst = lower_instance(p, afn_sym, &[], None, &[], afn_sym.module, 0)?;
        let afname = p.instances[afn_inst].fun.name.clone();
        let mut aargs = Vec::with_capacity(auth.params.len());
        for pm in &auth.params {
            let vname = match pm.kind {
                ApiParamKind::Request => env.req_var.clone(),
                ApiParamKind::SqliteDb => db_vars[pm.index as usize].clone(),
                ApiParamKind::Actor => env.actor_vars[pm.index as usize].clone(),
                _ => env.cap_vars[pm.index as usize].clone(),
            };
            aargs.push(p.expr_var(vname)?);
        }
        let acall = p.expr_call(afname, aargs)?;
        let ok_ctor = p.copy_text("Ok")?;
        let err_ctor = p.copy_text("Error")?;
        let none_ctor = p.copy_text("None")?;
        let some_ctor = p.copy_text("Some")?;
        let arms = if auth_mode == ApiAuthMode::Required {
            let aerr = p.fresh()?;
            let aev = p.expr_var(aerr.clone())?;
            let err_body = encode_domain_error(p, api, env, auth.error_type, auth.error_json, aev)?;
            vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![auth_var],
                    body: inner,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![aerr],
                    body: err_body,
                },
            ]
        } else {
            let opt_prin_src = p
                .types_overlay
                .builtin_applied("Option", vec![auth.principal]);
            let opt_prin_ty = lower_type(p, opt_prin_src, None)?;
            let ok_m = p.fresh()?;
            let aerr = p.fresh()?;
            let inner_err = make_inner(p, &auth_var, &db_vars)?;
            let ok_mv = p.expr_var(ok_m.clone())?;
            let some_p = p.expr_con(opt_prin_ty, some_ctor, vec![ok_mv])?;
            let ok_body = p.expr_let(auth_var.clone(), some_p, inner)?;
            let none_p = p.expr_con(opt_prin_ty, none_ctor, Vec::new())?;
            let err_body = p.expr_let(auth_var, none_p, inner_err)?;
            vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![ok_m],
                    body: ok_body,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![aerr],
                    body: err_body,
                },
            ]
        };
        inner = p.alloc_expr(Expr::Case { expr: acall, arms })?;
    }

    open_dbs(p, api, env, &need_db, &db_vars, inner)
}

fn execute_matched_route(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    route: &CheckedApiRoute,
    captured_var: &str,
) -> LowerResult<ExprId> {
    run_with_auth_and_dbs(
        p,
        api,
        env,
        route.auth_mode,
        &route.params,
        |p, auth_var, db_vars| {
            bind_route_params(p, api, env, route, captured_var, auth_var, db_vars)
        },
    )
}

fn open_dbs(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    need_db: &[bool],
    db_vars: &[String],
    mut inner: ExprId,
) -> LowerResult<ExprId> {
    for slot in (0..api.sqlites.len()).rev() {
        if !need_db[slot] {
            continue;
        }
        let cap0 = p.expr_var(env.cap_vars[0].clone())?;
        let path_e = p.expr_text(&api.sqlites[slot].path)?;
        let opened = p.expr_prim(
            Prim::Io(IoOp::Nullary(CoreIoNullaryOp::SqliteOpen)),
            vec![cap0, path_e],
        )?;
        let derr = p.fresh()?;
        let dev = p.expr_var(derr.clone())?;
        let err_resp = api_call(p, "sqlite_open_error_response", vec![dev])?;
        let ok_ctor = p.copy_text("Ok")?;
        let err_ctor = p.copy_text("Error")?;
        inner = p.alloc_expr(Expr::Case {
            expr: opened,
            arms: vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![db_vars[slot].clone()],
                    body: inner,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![derr],
                    body: err_resp,
                },
            ],
        })?;
    }

    Ok(inner)
}

fn call_wrap(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    wrap: &CheckedApiWrap,
    next: ExprId,
) -> LowerResult<ExprId> {
    let fn_sym = p.program.function(wrap.function).symbol;
    let inst = lower_instance(p, fn_sym, &[], None, &[], fn_sym.module, 0)?;
    let fname = p.instances[inst].fun.name.clone();
    let mut need_db = vec![false; api.sqlites.len()];
    let mut db_vars = vec![String::new(); api.sqlites.len()];
    let mut args = vec![p.expr_var(env.req_var.clone())?, next];
    for pm in &wrap.params {
        let var = match pm.kind {
            ApiParamKind::SqliteDb => {
                need_db[pm.index as usize] = true;
                db_vars[pm.index as usize] = p.fresh()?;
                db_vars[pm.index as usize].clone()
            }
            ApiParamKind::Actor => env.actor_vars[pm.index as usize].clone(),
            _ => env.cap_vars[pm.index as usize].clone(),
        };
        args.push(p.expr_var(var)?);
    }
    let call = p.expr_call(fname, args)?;
    open_dbs(p, api, env, &need_db, &db_vars, call)
}

fn text_eq(p: &mut Lowering<'_>, text_ty: TyId, a: ExprId, b: ExprId) -> LowerResult<ExprId> {
    p.expr_prim(Prim::Eq(text_ty), vec![a, b])
}

fn is_user_struct_type(p: &Lowering<'_>, ty: TypeId) -> bool {
    let st = p.source_type(ty);
    st.kind == SourceTypeKind::Named
        && st
            .owner
            .as_source()
            .is_some_and(|sym| p.program.interfaces.symbol(sym).decl_kind == SyntaxKind::Struct)
}

fn is_option_source_type(p: &Lowering<'_>, ty: TypeId) -> bool {
    let st = p.source_type(ty);
    st.kind == SourceTypeKind::Named
        && st.module.is_none()
        && st.name == "Option"
        && st.arguments.len() == 1
}

fn build_mcp_output_schema(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    json_ty: TyId,
    ty: TypeId,
    proof: Option<ProofId>,
) -> LowerResult<Option<ExprId>> {
    let Some(ok_pr) = proof else {
        return Ok(None);
    };
    let seen = empty_text_list(p)?;
    let inner = lower_json_schema(p, ok_pr, None, api.module, 0, seen)?;
    if is_user_struct_type(p, ty) {
        return Ok(Some(inner));
    }
    let obj_str = json_str(p, json_ty, "object")?;
    let val_req = json_str(p, json_ty, "value")?;
    let req_arr = json_arr(p, json_ty, vec![val_req])?;
    let props = json_obj(p, json_ty, vec![("value", inner)])?;
    let add_false = json_bool(p, json_ty, false)?;
    Ok(Some(json_obj(
        p,
        json_ty,
        vec![
            ("type", obj_str),
            ("properties", props),
            ("required", req_arr),
            ("additionalProperties", add_false),
        ],
    )?))
}

fn build_mcp_tools_json(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    mcp: &CheckedApiMcp,
) -> LowerResult<ExprId> {
    let json_src = lib_data_source(p, "Json", "Json")?;
    let json_ty = lower_type(p, json_src, None)?;
    let mut tool_objs = Vec::with_capacity(mcp.tools.len());

    for tool in &mcp.tools {
        let mut fields: Vec<(&str, ExprId)> = Vec::new();
        fields.push(("name", json_str(p, json_ty, &tool.name)?));
        if let Some(ref desc) = tool.description {
            fields.push(("description", json_str(p, json_ty, desc)?));
        }

        let mut prop_pairs: Vec<(String, ExprId)> = Vec::new();
        let mut req_names: Vec<ExprId> = Vec::new();
        let (out_ty, out_proof, is_read_only) = match &tool.kind {
            CheckedApiMcpToolKind::ActorCall {
                read_only,
                input_params,
                output_ty,
                output_json,
                ..
            } => {
                for (pname, pty, proof) in input_params {
                    let seen = empty_text_list(p)?;
                    let sv = lower_json_schema(p, *proof, None, api.module, 0, seen)?;
                    prop_pairs.push((pname.clone(), sv));
                    if !is_option_source_type(p, *pty) {
                        req_names.push(json_str(p, json_ty, pname)?);
                    }
                }
                (*output_ty, *output_json, *read_only)
            }
            CheckedApiMcpToolKind::HandlerFn {
                params,
                ok_type,
                ok_json,
                ..
            } => {
                for pm in params {
                    if pm.kind != ApiParamKind::McpArg {
                        continue;
                    }
                    let Some(proof) = pm.json else {
                        return p.refuse(
                            ErrorCode::LowerUnfinished,
                            "MCP arg parameter missing Json proof",
                        );
                    };
                    let seen = empty_text_list(p)?;
                    let sv = lower_json_schema(p, proof, None, api.module, 0, seen)?;
                    prop_pairs.push((pm.name.clone(), sv));
                    if !is_option_source_type(p, pm.ty) {
                        req_names.push(json_str(p, json_ty, &pm.name)?);
                    }
                }
                (*ok_type, *ok_json, false)
            }
        };

        let type_obj = json_str(p, json_ty, "object")?;
        let props_obj = json_obj_owned(p, json_ty, prop_pairs)?;
        let req_arr = json_arr(p, json_ty, req_names)?;
        let add_false = json_bool(p, json_ty, false)?;
        let input_schema = json_obj(
            p,
            json_ty,
            vec![
                ("type", type_obj),
                ("properties", props_obj),
                ("required", req_arr),
                ("additionalProperties", add_false),
            ],
        )?;
        fields.push(("inputSchema", input_schema));

        if let Some(os) = build_mcp_output_schema(p, api, json_ty, out_ty, out_proof)? {
            fields.push(("outputSchema", os));
        }
        if is_read_only {
            let ro_true = json_bool(p, json_ty, true)?;
            let ro = json_obj(p, json_ty, vec![("readOnlyHint", ro_true)])?;
            fields.push(("annotations", ro));
        }
        tool_objs.push(json_obj(p, json_ty, fields)?);
    }

    json_arr(p, json_ty, tool_objs)
}

fn wrap_mcp_structured_ok(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    id_var: &str,
    ok_ty: TypeId,
    ok_json: Option<ProofId>,
    val_expr: ExprId,
) -> LowerResult<ExprId> {
    let json_src = lib_data_source(p, "Json", "Json")?;
    let json_ty = lower_type(p, json_src, None)?;
    let opt_json_src = p.types_overlay.builtin_applied("Option", vec![json_src]);
    let opt_json_ty = lower_type(p, opt_json_src, None)?;
    let empty_txt = p.expr_text("")?;
    let id_e = p.expr_var(id_var.to_string())?;

    if let Some(proof) = ok_json {
        let v_var = p.fresh()?;
        let vv = p.expr_var(v_var.clone())?;
        let encoded = lower_to_json(p, proof, None, api.module, 0, vv)?;
        let sc = if is_user_struct_type(p, ok_ty) {
            encoded
        } else {
            json_obj(p, json_ty, vec![("value", encoded)])?
        };
        let some_ctor = p.copy_text("Some")?;
        let some_sc = p.expr_con(opt_json_ty, some_ctor, vec![sc])?;
        let call = api_call(p, "mcp_tool_ok", vec![id_e, some_sc, empty_txt])?;
        p.expr_let(v_var, val_expr, call)
    } else {
        let tmp = p.fresh()?;
        let none_ctor = p.copy_text("None")?;
        let none_sc = p.expr_con(opt_json_ty, none_ctor, Vec::new())?;
        let call = api_call(p, "mcp_tool_ok", vec![id_e, none_sc, empty_txt])?;
        p.expr_let(tmp, val_expr, call)
    }
}

struct McpDecodeTarget<'a> {
    api_module: ModuleId,
    id_var: &'a str,
    args_var: &'a str,
    pname: &'a str,
    pty: TypeId,
    proof: ProofId,
    var_name: &'a str,
}

fn decode_mcp_param(
    p: &mut Lowering<'_>,
    target: &McpDecodeTarget<'_>,
    body: ExprId,
) -> LowerResult<ExprId> {
    let path_e = p.expr_text("")?;
    let strict_e = p.expr_bool(true)?;
    let pname_e = p.expr_text(target.pname)?;
    let av = p.expr_var(target.args_var.to_string())?;

    let decode_from =
        |p: &mut Lowering<'_>, raw_expr: ExprId, ok_body: ExprId| -> LowerResult<ExprId> {
            let decoded = lower_from_json(
                p,
                target.proof,
                None,
                target.api_module,
                0,
                raw_expr,
                path_e,
                strict_e,
            )?;
            let dec_err = p.fresh()?;
            let dev = p.expr_var(dec_err.clone())?;
            let iv = p.expr_var(target.id_var.to_string())?;
            let ptxt = p.expr_text(target.pname)?;
            let err_resp = api_call(p, "mcp_decode_error", vec![iv, ptxt, dev])?;
            let ok_ctor = p.copy_text("Ok")?;
            let err_ctor = p.copy_text("Error")?;
            p.alloc_expr(Expr::Case {
                expr: decoded,
                arms: vec![
                    Arm {
                        ctor: ok_ctor,
                        names: vec![target.var_name.to_string()],
                        body: ok_body,
                    },
                    Arm {
                        ctor: err_ctor,
                        names: vec![dec_err],
                        body: err_resp,
                    },
                ],
            })
        };

    if is_option_source_type(p, target.pty) {
        let raw_expr = api_call(p, "mcp_object_get_optional", vec![av, pname_e])?;
        decode_from(p, raw_expr, body)
    } else {
        let req_res = api_call(p, "mcp_object_get_required", vec![av, pname_e])?;
        let raw_var = p.fresh()?;
        let rv = p.expr_var(raw_var.clone())?;
        let dec_case = decode_from(p, rv, body)?;
        let msg_var = p.fresh()?;
        let mv = p.expr_var(msg_var.clone())?;
        let iv2 = p.expr_var(target.id_var.to_string())?;
        let missing_resp = api_call(p, "mcp_missing_arg_response", vec![iv2, mv])?;
        let ok_ctor = p.copy_text("Ok")?;
        let err_ctor = p.copy_text("Error")?;
        p.alloc_expr(Expr::Case {
            expr: req_res,
            arms: vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![raw_var],
                    body: dec_case,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![msg_var],
                    body: missing_resp,
                },
            ],
        })
    }
}

fn check_unknown_mcp_args(
    p: &mut Lowering<'_>,
    env: &DispatchEnv,
    id_var: &str,
    args_var: &str,
    allowed_names: &[&str],
    inner: ExprId,
) -> LowerResult<ExprId> {
    let mut allowed_exprs = Vec::with_capacity(allowed_names.len());
    for name in allowed_names {
        allowed_exprs.push(p.expr_text(name)?);
    }
    let allowed_list = p.expr_lit_list(env.text_ty, allowed_exprs)?;
    let av = p.expr_var(args_var.to_string())?;
    let unk = api_call(p, "mcp_unknown_argument", vec![av, allowed_list])?;
    let bad_var = p.fresh()?;
    let bv = p.expr_var(bad_var.clone())?;
    let iv = p.expr_var(id_var.to_string())?;
    let err_resp = api_call(p, "mcp_unknown_arg_response", vec![iv, bv])?;
    let none_ctor = p.copy_text("None")?;
    let some_ctor = p.copy_text("Some")?;
    p.alloc_expr(Expr::Case {
        expr: unk,
        arms: vec![
            Arm {
                ctor: none_ctor,
                names: Vec::new(),
                body: inner,
            },
            Arm {
                ctor: some_ctor,
                names: vec![bad_var],
                body: err_resp,
            },
        ],
    })
}

fn execute_mcp_actor_tool(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    tool: &CheckedApiMcpTool,
    id_var: &str,
    args_var: &str,
) -> LowerResult<ExprId> {
    let CheckedApiMcpToolKind::ActorCall {
        actor_slot,
        service_idx,
        tool_idx,
        input_params,
        output_ty,
        output_json,
        error_json,
        ..
    } = &tool.kind
    else {
        return p.refuse(ErrorCode::LowerUnfinished, "expected ActorCall MCP tool");
    };

    let svc = &p.program.services[service_idx.0 as usize];
    let reply_kind = svc.tools[*tool_idx as usize].reply;
    let fn_id = svc.tools[*tool_idx as usize].function;
    let sig_id = p.program.function(fn_id).signature;
    let Some(ft) = p.program.signatures.functions[sig_id.index()].ty else {
        return p.refuse(ErrorCode::LowerUnfinished, "actor tool missing signature");
    };
    let fn_sig_args = p.source_type(ft).arguments.clone();
    let raw_ret_ty = lower_type(p, fn_sig_args[fn_sig_args.len() - 1], None)?;
    let mut sim_arg_tys = Vec::with_capacity(input_params.len());
    let mut arg_vars = Vec::with_capacity(input_params.len());
    for (_, pty, _) in input_params {
        sim_arg_tys.push(lower_type(p, *pty, None)?);
        arg_vars.push(p.fresh()?);
    }

    let mut send_args = Vec::with_capacity(1 + arg_vars.len());
    send_args.push(p.expr_var(env.actor_vars[*actor_slot as usize].clone())?);
    for av in &arg_vars {
        send_args.push(p.expr_var(av.clone())?);
    }
    let desc = p.number_text(u64::from(service_idx.0))?;
    let tool_num = p.number_text(u64::from(*tool_idx))?;
    let sent = p.expr_prim(
        Prim::Sim(SimOp::Send {
            descriptor: CoreNatural { digits: desc },
            tool: CoreNatural { digits: tool_num },
            arguments: sim_arg_tys,
            result: raw_ret_ty,
        }),
        send_args,
    )?;

    let raw_v = p.fresh()?;
    let sim_err_v = p.fresh()?;
    let rv_e = p.expr_var(raw_v.clone())?;
    let ok_body = if let Some(ejson) = error_json {
        let ok_v = p.fresh()?;
        let err_v = p.fresh()?;
        let ok_e = p.expr_var(ok_v.clone())?;
        let val_e = if matches!(reply_kind, ServiceReply::ResultUpdate) {
            p.expr_proj(ok_e, 1)?
        } else {
            ok_e
        };
        let ok_branch = wrap_mcp_structured_ok(p, api, id_var, *output_ty, *output_json, val_e)?;
        let ev = p.expr_var(err_v.clone())?;
        let ej = lower_to_json(p, *ejson, None, api.module, 0, ev)?;
        let id_e = p.expr_var(id_var.to_string())?;
        let err_branch = api_call(p, "mcp_tool_err", vec![id_e, ej])?;
        let ok_ctor = p.copy_text("Ok")?;
        let err_ctor = p.copy_text("Error")?;
        p.alloc_expr(Expr::Case {
            expr: rv_e,
            arms: vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![ok_v],
                    body: ok_branch,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![err_v],
                    body: err_branch,
                },
            ],
        })?
    } else {
        let val_e = if matches!(reply_kind, ServiceReply::Update) {
            p.expr_proj(rv_e, 1)?
        } else {
            rv_e
        };
        wrap_mcp_structured_ok(p, api, id_var, *output_ty, *output_json, val_e)?
    };
    let sev = p.expr_var(sim_err_v.clone())?;
    let id_e2 = p.expr_var(id_var.to_string())?;
    let err_body = api_call(p, "mcp_actor_down", vec![id_e2, sev])?;
    let ok_ctor = p.copy_text("Ok")?;
    let err_ctor = p.copy_text("Error")?;
    let mut inner = p.alloc_expr(Expr::Case {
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
    })?;

    for (idx, (pname, pty, proof)) in input_params.iter().enumerate().rev() {
        inner = decode_mcp_param(
            p,
            &McpDecodeTarget {
                api_module: api.module,
                id_var,
                args_var,
                pname,
                pty: *pty,
                proof: *proof,
                var_name: &arg_vars[idx],
            },
            inner,
        )?;
    }
    let allowed: Vec<&str> = input_params.iter().map(|(n, _, _)| n.as_str()).collect();
    check_unknown_mcp_args(p, env, id_var, args_var, &allowed, inner)
}

fn execute_mcp_handler_tool(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    tool: &CheckedApiMcpTool,
    id_var: &str,
    args_var: &str,
) -> LowerResult<ExprId> {
    let CheckedApiMcpToolKind::HandlerFn {
        function,
        auth_mode,
        params,
        returns_result,
        ok_type,
        ok_json,
        error_json,
        ..
    } = &tool.kind
    else {
        return p.refuse(ErrorCode::LowerUnfinished, "expected HandlerFn MCP tool");
    };

    run_with_auth_and_dbs(p, api, env, *auth_mode, params, |p, auth_var, db_vars| {
        let mut arg_vars = Vec::with_capacity(params.len());
        for pm in params {
            let v = match pm.kind {
                ApiParamKind::Auth | ApiParamKind::AuthOptional => auth_var.to_string(),
                ApiParamKind::Request => env.req_var.clone(),
                ApiParamKind::SqliteDb => db_vars[pm.index as usize].clone(),
                ApiParamKind::Actor => env.actor_vars[pm.index as usize].clone(),
                ApiParamKind::Capability => env.cap_vars[pm.index as usize].clone(),
                _ => p.fresh()?,
            };
            arg_vars.push(v);
        }

        let fn_sym = p.program.function(*function).symbol;
        let fn_inst = lower_instance(p, fn_sym, &[], None, &[], fn_sym.module, 0)?;
        let fname = p.instances[fn_inst].fun.name.clone();
        let mut call_args = Vec::with_capacity(arg_vars.len());
        for av in &arg_vars {
            call_args.push(p.expr_var(av.clone())?);
        }
        let call = p.expr_call(fname, call_args)?;

        let mut inner = if *returns_result {
            let ok_v = p.fresh()?;
            let err_v = p.fresh()?;
            let ov = p.expr_var(ok_v.clone())?;
            let ok_branch = wrap_mcp_structured_ok(p, api, id_var, *ok_type, *ok_json, ov)?;
            let Some(ejson) = error_json else {
                return p.refuse(
                    ErrorCode::LowerUnfinished,
                    "Result MCP tool missing error proof",
                );
            };
            let ev = p.expr_var(err_v.clone())?;
            let ej = lower_to_json(p, *ejson, None, api.module, 0, ev)?;
            let id_e = p.expr_var(id_var.to_string())?;
            let err_branch = api_call(p, "mcp_tool_err", vec![id_e, ej])?;
            let ok_ctor = p.copy_text("Ok")?;
            let err_ctor = p.copy_text("Error")?;
            p.alloc_expr(Expr::Case {
                expr: call,
                arms: vec![
                    Arm {
                        ctor: ok_ctor,
                        names: vec![ok_v],
                        body: ok_branch,
                    },
                    Arm {
                        ctor: err_ctor,
                        names: vec![err_v],
                        body: err_branch,
                    },
                ],
            })?
        } else {
            wrap_mcp_structured_ok(p, api, id_var, *ok_type, *ok_json, call)?
        };

        let mut allowed: Vec<&str> = Vec::new();
        for (idx, pm) in params.iter().enumerate().rev() {
            if pm.kind != ApiParamKind::McpArg {
                continue;
            }
            let Some(proof) = pm.json else {
                return p.refuse(ErrorCode::LowerUnfinished, "MCP arg missing Json proof");
            };
            allowed.push(&pm.name);
            inner = decode_mcp_param(
                p,
                &McpDecodeTarget {
                    api_module: api.module,
                    id_var,
                    args_var,
                    pname: &pm.name,
                    pty: pm.ty,
                    proof,
                    var_name: &arg_vars[idx],
                },
                inner,
            )?;
        }
        allowed.reverse();
        check_unknown_mcp_args(p, env, id_var, args_var, &allowed, inner)
    })
}

fn execute_mcp_endpoint(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    mcp_idx: usize,
) -> LowerResult<ExprId> {
    let mcp = &api.mcps[mcp_idx];
    p.span = p.syntax_node(api.module, mcp.syntax).span;
    let tools_json = build_mcp_tools_json(p, api, mcp)?;
    let mod_name = p.module_name(api.module).to_string();
    let mod_e = p.expr_text(&mod_name)?;
    let req_e = p.expr_var(env.req_var.clone())?;
    let parsed = api_call(p, "mcp_parse_request", vec![req_e, mod_e, tools_json])?;

    let reply_res_var = p.fresh()?;
    let reply_body = p.expr_var(reply_res_var.clone())?;
    let id_var = p.fresh()?;
    let tname_var = p.fresh()?;
    let args_var = p.fresh()?;

    let id_e = p.expr_var(id_var.clone())?;
    let tname_e = p.expr_var(tname_var.clone())?;
    let mut call_dispatch = api_call(p, "mcp_unknown_tool_response", vec![id_e, tname_e])?;
    for tool in mcp.tools.iter().rev() {
        let tn_e = p.expr_var(tname_var.clone())?;
        let lit_e = p.expr_text(&tool.name)?;
        let cond = text_eq(p, env.text_ty, tn_e, lit_e)?;
        let then_body = match &tool.kind {
            CheckedApiMcpToolKind::ActorCall { .. } => {
                let auth = if api.auth.is_some() {
                    ApiAuthMode::Required
                } else {
                    ApiAuthMode::None
                };
                run_with_auth_and_dbs(p, api, env, auth, &[], |p, _, _| {
                    execute_mcp_actor_tool(p, api, env, tool, &id_var, &args_var)
                })?
            }
            CheckedApiMcpToolKind::HandlerFn { .. } => {
                execute_mcp_handler_tool(p, api, env, tool, &id_var, &args_var)?
            }
        };
        call_dispatch = p.expr_if(cond, then_body, call_dispatch)?;
    }

    let reply_ctor = p.copy_text("McpReply")?;
    let call_ctor = p.copy_text("McpCall")?;
    p.alloc_expr(Expr::Case {
        expr: parsed,
        arms: vec![
            Arm {
                ctor: reply_ctor,
                names: vec![reply_res_var],
                body: reply_body,
            },
            Arm {
                ctor: call_ctor,
                names: vec![id_var, tname_var, args_var],
                body: call_dispatch,
            },
        ],
    })
}

fn emit_single_mcp_fn(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    base_env: &DispatchEnv,
    mcp_idx: usize,
) -> LowerResult<String> {
    let mcp = &api.mcps[mcp_idx];
    p.span = p.syntax_node(api.module, mcp.syntax).span;
    let req_p = p.fresh()?;
    let body_p = p.fresh()?;
    let mut params = vec![
        p.make_param(req_p.clone(), base_env.req_ty)?,
        p.make_param(body_p.clone(), base_env.bytes_ty)?,
    ];
    let mut rcaps = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        let cv = p.fresh()?;
        let cty = builtin_ty(p, cname)?;
        params.push(p.make_param(cv.clone(), cty)?);
        rcaps.push(cv);
    }
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut ractors = Vec::with_capacity(api.actors.len());
    for _ in 0..api.actors.len() {
        let av = p.fresh()?;
        params.push(p.make_param(av.clone(), sim_ty)?);
        ractors.push(av);
    }

    let suffix = format!(".%api.mcp.{mcp_idx}");
    let fn_idx = new_generated_fn(p, api.module, &suffix, params, base_env.res_ty)?;
    let fn_name = p.instances[fn_idx].fun.name.clone();
    let mut req_vars = vec![req_p];
    for _ in &mcp.wraps {
        req_vars.push(p.fresh()?);
    }
    let mut renv = base_env.clone();
    renv.req_var.clone_from(&req_vars[mcp.wraps.len()]);
    renv.req_body = body_p;
    renv.cap_vars = rcaps;
    renv.actor_vars = ractors;

    let mut body = execute_mcp_endpoint(p, api, &renv, mcp_idx)?;
    for (level, wrap) in mcp.wraps.iter().enumerate().rev() {
        let param = p.make_param(req_vars[level + 1].clone(), base_env.req_ty)?;
        let next = alloc_named_closure(p, &fn_name, vec![param], body)?;
        renv.req_var.clone_from(&req_vars[level]);
        body = call_wrap(p, api, &renv, &api.wraps[*wrap as usize], next)?;
    }
    p.instances[fn_idx].fun.body = body;
    p.instances[fn_idx].body_set = true;
    Ok(p.instances[fn_idx].fun.name.clone())
}

fn builtin_openapi_fallback(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    path_matched_var: &str,
) -> LowerResult<ExprId> {
    let pmv = p.expr_var(path_matched_var.to_string())?;
    let m405 = api_call(p, "method_not_allowed_response", Vec::new())?;
    let m404 = api_call(p, "not_found_response", Vec::new())?;
    let not_found_or_405 = p.expr_if(pmv, m405, m404)?;

    // GET /docs
    let rm1 = p.expr_var(env.req_method.clone())?;
    let get1 = p.expr_text("GET")?;
    let docs_cond = text_eq(p, env.text_ty, rm1, get1)?;
    let mod_name = p.module_name(api.module).to_string();
    let mod_e = p.expr_text(&mod_name)?;
    let docs_html = api_call(p, "openapi_docs_html", vec![mod_e])?;
    let docs_405 = api_call(p, "method_not_allowed_response", Vec::new())?;
    let docs_if = p.expr_if(docs_cond, docs_html, docs_405)?;

    let docs_pat = p.expr_text("/docs")?;
    let rp1 = p.expr_var(env.req_path.clone())?;
    let docs_match = api_call(p, "match_path", vec![docs_pat, rp1])?;
    let docs_ign = p.fresh()?;
    let none_ctor = p.copy_text("None")?;
    let some_ctor = p.copy_text("Some")?;
    let docs_case = p.alloc_expr(Expr::Case {
        expr: docs_match,
        arms: vec![
            Arm {
                ctor: none_ctor,
                names: Vec::new(),
                body: not_found_or_405,
            },
            Arm {
                ctor: some_ctor,
                names: vec![docs_ign],
                body: docs_if,
            },
        ],
    })?;

    // GET /openapi.json
    let call_oa = p.expr_call(env.openapi_fn_name.clone(), Vec::new())?;
    let oa_bytes = p.expr_prim(Prim::Text(CoreTextOp::Bytes), vec![call_oa])?;
    let text_src = p.types_overlay.builtin("Text");
    let pair_src = p.types_overlay.alloc(SourceType {
        kind: SourceTypeKind::Tuple,
        name: "()".to_string(),
        module: None,
        owner: TypeOwner::None,
        arguments: vec![text_src, text_src],
        height: 1,
        param_index: None,
        parameters: 0,
    });
    let hdr_pair_ty = lower_type(p, pair_src, None)?;
    let ct_k = p.expr_text("Content-Type")?;
    let ct_v = p.expr_text("application/json")?;
    let hdr_tup = p.expr_tuple(vec![ct_k, ct_v])?;
    let hdrs = p.expr_lit_list(hdr_pair_ty, vec![hdr_tup])?;
    let code200 = p.expr_int(200)?;
    let oa_res = api_call(p, "response", vec![code200, hdrs, oa_bytes])?;

    let rm2 = p.expr_var(env.req_method.clone())?;
    let get2 = p.expr_text("GET")?;
    let oa_cond = text_eq(p, env.text_ty, rm2, get2)?;
    let oa_405 = api_call(p, "method_not_allowed_response", Vec::new())?;
    let oa_if = p.expr_if(oa_cond, oa_res, oa_405)?;

    let oa_pat = p.expr_text("/openapi.json")?;
    let rp2 = p.expr_var(env.req_path.clone())?;
    let oa_match = api_call(p, "match_path", vec![oa_pat, rp2])?;
    let oa_ign = p.fresh()?;
    let oa_none = p.copy_text("None")?;
    let oa_some = p.copy_text("Some")?;
    p.alloc_expr(Expr::Case {
        expr: oa_match,
        arms: vec![
            Arm {
                ctor: oa_none,
                names: Vec::new(),
                body: docs_case,
            },
            Arm {
                ctor: oa_some,
                names: vec![oa_ign],
                body: oa_if,
            },
        ],
    })
}

fn dispatch_mcp_paths(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    mut out: ExprId,
) -> LowerResult<ExprId> {
    for (mcp_idx, mcp) in api.mcps.iter().enumerate().rev() {
        let mcp_pat = p.expr_text(&mcp.path)?;
        let rp_m = p.expr_var(env.req_path.clone())?;
        // Match the same literal path as the native transport's admission policy.
        let m_match = text_eq(p, env.text_ty, mcp_pat, rp_m)?;
        let mut margs = Vec::with_capacity(2 + env.cap_vars.len() + env.actor_vars.len());
        margs.push(p.expr_var(env.req_var.clone())?);
        margs.push(p.expr_var(env.req_body.clone())?);
        for cv in &env.cap_vars {
            margs.push(p.expr_var(cv.clone())?);
        }
        for av in &env.actor_vars {
            margs.push(p.expr_var(av.clone())?);
        }
        let mcall = p.expr_call(env.mcp_fn_names[mcp_idx].clone(), margs)?;
        out = p.expr_if(m_match, mcall, out)?;
    }

    Ok(out)
}

fn emit_single_route_fn(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    base_env: &DispatchEnv,
    route_idx: usize,
) -> LowerResult<String> {
    let route = &api.routes[route_idx];
    p.span = p.syntax_node(api.module, route.syntax).span;
    let text_src = p.types_overlay.builtin("Text");
    let list_text_src = p.types_overlay.builtin_applied("List", vec![text_src]);
    let list_text_ty = lower_type(p, list_text_src, None)?;

    let req_p = p.fresh()?;
    let body_p = p.fresh()?;
    let cap_p = p.fresh()?;
    let mut params = vec![
        p.make_param(req_p.clone(), base_env.req_ty)?,
        p.make_param(body_p.clone(), base_env.bytes_ty)?,
        p.make_param(cap_p.clone(), list_text_ty)?,
    ];
    let mut rcaps = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        let cv = p.fresh()?;
        let cty = builtin_ty(p, cname)?;
        params.push(p.make_param(cv.clone(), cty)?);
        rcaps.push(cv);
    }
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut ractors = Vec::with_capacity(api.actors.len());
    for _ in 0..api.actors.len() {
        let av = p.fresh()?;
        params.push(p.make_param(av.clone(), sim_ty)?);
        ractors.push(av);
    }

    let suffix = format!(".%api.route.{route_idx}");
    let fn_idx = new_generated_fn(p, api.module, &suffix, params, base_env.res_ty)?;

    let fn_name = p.instances[fn_idx].fun.name.clone();
    let mut req_vars = vec![req_p];
    for _ in &route.wraps {
        req_vars.push(p.fresh()?);
    }
    let mut renv = base_env.clone();
    renv.req_var.clone_from(&req_vars[route.wraps.len()]);
    renv.req_body = body_p;
    renv.cap_vars = rcaps;
    renv.actor_vars = ractors;
    let mut body = execute_matched_route(p, api, &renv, route, &cap_p)?;
    for (level, wrap) in route.wraps.iter().enumerate().rev() {
        let param = p.make_param(req_vars[level + 1].clone(), base_env.req_ty)?;
        let next = alloc_named_closure(p, &fn_name, vec![param], body)?;
        renv.req_var.clone_from(&req_vars[level]);
        body = call_wrap(p, api, &renv, &api.wraps[*wrap as usize], next)?;
    }
    p.instances[fn_idx].fun.body = body;
    p.instances[fn_idx].body_set = true;
    Ok(p.instances[fn_idx].fun.name.clone())
}

const ROUTE_CHUNK_SIZE: usize = 24;

fn make_jump1(p: &mut Lowering<'_>, label: String, arg: ExprId) -> LowerResult<ExprId> {
    p.alloc_expr(Expr::Jump {
        name: label,
        args: vec![arg],
    })
}

/// Iteratively constructs the route-matching join chain for `route_range` (zero recursion),
/// tail-calling `next_chunk_fn_name` when falling through or `builtin_openapi_fallback` at the end.
fn build_route_chunk_chain(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    env: &DispatchEnv,
    route_range: std::ops::Range<usize>,
    route_fn_names: &[String],
    init_matched: &str,
    next_chunk_fn_name: Option<&str>,
) -> LowerResult<ExprId> {
    let chunk_len = route_range.len();
    let mut matched_vars = Vec::with_capacity(chunk_len + 1);
    matched_vars.push(init_matched.to_string());
    let mut join_labels = Vec::with_capacity(chunk_len);
    for _ in 0..chunk_len {
        join_labels.push(p.fresh()?);
        matched_vars.push(p.fresh()?);
    }

    let mut chain = if let Some(next_fn) = next_chunk_fn_name {
        let mut next_args = Vec::with_capacity(5 + env.cap_vars.len() + env.actor_vars.len());
        next_args.push(p.expr_var(env.req_var.clone())?);
        next_args.push(p.expr_var(env.req_method.clone())?);
        next_args.push(p.expr_var(env.req_path.clone())?);
        next_args.push(p.expr_var(env.req_body.clone())?);
        next_args.push(p.expr_var(matched_vars[chunk_len].clone())?);
        for cv in &env.cap_vars {
            next_args.push(p.expr_var(cv.clone())?);
        }
        for av in &env.actor_vars {
            next_args.push(p.expr_var(av.clone())?);
        }
        p.expr_call(next_fn.to_string(), next_args)?
    } else {
        builtin_openapi_fallback(p, api, env, &matched_vars[chunk_len])?
    };
    let bool_ty = builtin_ty(p, "Bool")?;

    for (local_idx, idx) in route_range.enumerate().rev() {
        let route = &api.routes[idx];
        p.span = p.syntax_node(api.module, route.syntax).span;
        let join_label = join_labels[local_idx].clone();
        let joined_matched = matched_vars[local_idx + 1].clone();
        let prev_matched = &matched_vars[local_idx];

        let pat_e = p.expr_text(&route.path)?;
        let rp = p.expr_var(env.req_path.clone())?;
        let match_call = api_call(p, "match_path", vec![pat_e, rp])?;
        let captured = p.fresh()?;

        let mut call_args = Vec::with_capacity(3 + api.capabilities.len() + api.actors.len());
        call_args.push(p.expr_var(env.req_var.clone())?);
        call_args.push(p.expr_var(env.req_body.clone())?);
        call_args.push(p.expr_var(captured.clone())?);
        for cv in &env.cap_vars {
            call_args.push(p.expr_var(cv.clone())?);
        }
        for av in &env.actor_vars {
            call_args.push(p.expr_var(av.clone())?);
        }
        let rcall = p.expr_call(route_fn_names[idx].clone(), call_args)?;

        let rm = p.expr_var(env.req_method.clone())?;
        let mstr = p.expr_text(method_upper(route.method))?;
        let mcond = text_eq(p, env.text_ty, rm, mstr)?;
        let t_lit = p.expr_bool(true)?;
        let m_else = make_jump1(p, join_label.clone(), t_lit)?;
        let method_if = p.expr_if(mcond, rcall, m_else)?;

        let pmv = p.expr_var(prev_matched.clone())?;
        let none_j = make_jump1(p, join_label.clone(), pmv)?;
        let none_ctor = p.copy_text("None")?;
        let some_ctor = p.copy_text("Some")?;
        let mcase = p.alloc_expr(Expr::Case {
            expr: match_call,
            arms: vec![
                Arm {
                    ctor: none_ctor,
                    names: Vec::new(),
                    body: none_j,
                },
                Arm {
                    ctor: some_ctor,
                    names: vec![captured],
                    body: method_if,
                },
            ],
        })?;

        let jp0 = p.make_param(joined_matched, bool_ty)?;
        chain = p.alloc_expr(Expr::Join {
            name: join_label,
            params: vec![jp0],
            body: chain,
            rest: mcase,
        })?;
    }

    Ok(chain)
}

fn emit_route_chunks(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    base_env: &DispatchEnv,
    route_fn_names: &[String],
) -> LowerResult<Option<String>> {
    let total = api.routes.len();
    if total <= ROUTE_CHUNK_SIZE {
        return Ok(None);
    }
    let bool_ty = builtin_ty(p, "Bool")?;
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut cap_tys = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        cap_tys.push(builtin_ty(p, cname)?);
    }

    let num_chunks = total.div_ceil(ROUTE_CHUNK_SIZE);
    let mut next_chunk_name: Option<String> = None;

    for chunk_idx in (1..num_chunks).rev() {
        let start = chunk_idx * ROUTE_CHUNK_SIZE;
        let end = (start + ROUTE_CHUNK_SIZE).min(total);

        let c_req = p.fresh()?;
        let c_method = p.fresh()?;
        let c_path = p.fresh()?;
        let c_body = p.fresh()?;
        let c_matched = p.fresh()?;
        let mut params = vec![
            p.make_param(c_req.clone(), base_env.req_ty)?,
            p.make_param(c_method.clone(), base_env.text_ty)?,
            p.make_param(c_path.clone(), base_env.text_ty)?,
            p.make_param(c_body.clone(), base_env.bytes_ty)?,
            p.make_param(c_matched.clone(), bool_ty)?,
        ];
        let mut c_caps = Vec::with_capacity(cap_tys.len());
        for &cty in &cap_tys {
            let cv = p.fresh()?;
            params.push(p.make_param(cv.clone(), cty)?);
            c_caps.push(cv);
        }
        let mut c_actors = Vec::with_capacity(api.actors.len());
        for _ in 0..api.actors.len() {
            let av = p.fresh()?;
            params.push(p.make_param(av.clone(), sim_ty)?);
            c_actors.push(av);
        }

        let suffix = format!(".%api.route.chunk.{chunk_idx}");
        let fn_idx = new_generated_fn(p, api.module, &suffix, params, base_env.res_ty)?;
        let fn_name = p.instances[fn_idx].fun.name.clone();

        let chunk_env = DispatchEnv {
            openapi_fn_name: base_env.openapi_fn_name.clone(),
            mcp_fn_names: base_env.mcp_fn_names.clone(),
            req_ty: base_env.req_ty,
            res_ty: base_env.res_ty,
            text_ty: base_env.text_ty,
            bytes_ty: base_env.bytes_ty,
            req_var: c_req,
            req_method: c_method,
            req_path: c_path,
            req_body: c_body,
            cap_vars: c_caps,
            actor_vars: c_actors,
        };

        let body = build_route_chunk_chain(
            p,
            api,
            &chunk_env,
            start..end,
            route_fn_names,
            &c_matched,
            next_chunk_name.as_deref(),
        )?;
        p.instances[fn_idx].fun.body = body;
        p.instances[fn_idx].body_set = true;
        next_chunk_name = Some(fn_name);
    }

    Ok(next_chunk_name)
}

fn emit_wire_fn(p: &mut Lowering<'_>, api: &CheckedApi, disp_fn_name: &str) -> LowerResult<()> {
    let req_src = lib_data_source(p, "Api", "Request")?;
    let req_ty = lower_type(p, req_src, None)?;
    let text_ty = builtin_ty(p, "Text")?;
    let bytes_ty = builtin_ty(p, "Bytes")?;

    let text_src = p.types_overlay.builtin("Text");
    let bytes_src = p.types_overlay.builtin("Bytes");
    let int_src = p.types_overlay.builtin("Int");
    let pair_src = p.types_overlay.alloc(SourceType {
        kind: SourceTypeKind::Tuple,
        name: "()".to_string(),
        module: None,
        owner: TypeOwner::None,
        arguments: vec![text_src, text_src],
        height: 1,
        param_index: None,
        parameters: 0,
    });
    let hdrs_src = p.types_overlay.builtin_applied("List", vec![pair_src]);
    let eff_src = lib_data_source(p, "Api", "Effect")?;
    let effs_src = p.types_overlay.builtin_applied("List", vec![eff_src]);
    let ret_src = p.types_overlay.alloc(SourceType {
        kind: SourceTypeKind::Tuple,
        name: "()".to_string(),
        module: None,
        owner: TypeOwner::None,
        arguments: vec![int_src, hdrs_src, bytes_src, effs_src],
        height: 3,
        param_index: None,
        parameters: 0,
    });
    let hdrs_ty = lower_type(p, hdrs_src, None)?;
    let ret_ty = lower_type(p, ret_src, None)?;

    let p_method = p.fresh()?;
    let p_target = p.fresh()?;
    let p_headers = p.fresh()?;
    let p_body = p.fresh()?;
    let mut params = vec![
        p.make_param(p_method.clone(), text_ty)?,
        p.make_param(p_target.clone(), text_ty)?,
        p.make_param(p_headers.clone(), hdrs_ty)?,
        p.make_param(p_body.clone(), bytes_ty)?,
    ];
    let mut cap_names = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        let v = p.fresh()?;
        let ty = builtin_ty(p, cname)?;
        params.push(p.make_param(v.clone(), ty)?);
        cap_names.push(v);
    }
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut actor_names = Vec::with_capacity(api.actors.len());
    for _ in 0..api.actors.len() {
        let v = p.fresh()?;
        params.push(p.make_param(v.clone(), sim_ty)?);
        actor_names.push(v);
    }

    let wire_idx = new_generated_fn(p, api.module, ".%api.wire", params, ret_ty)?;

    let pm_e = p.expr_var(p_method)?;
    let pt_e = p.expr_var(p_target)?;
    let base_req = api_call(p, "request", vec![pm_e, pt_e])?;
    let rm = p.fresh()?;
    let rp = p.fresh()?;
    let rq = p.fresh()?;
    let ign1 = p.fresh()?;
    let ign2 = p.fresh()?;

    let req_ctor = p.copy_text("Request")?;
    let f0 = p.expr_var(rm.clone())?;
    let f1 = p.expr_var(rp.clone())?;
    let f2 = p.expr_var(rq.clone())?;
    let f3 = p.expr_var(p_headers)?;
    let f4 = p.expr_var(p_body)?;
    let full_req = p.expr_con(req_ty, req_ctor, vec![f0, f1, f2, f3, f4])?;

    let req_v = p.fresh()?;
    let mut dargs = Vec::with_capacity(1 + cap_names.len() + actor_names.len());
    dargs.push(p.expr_var(req_v.clone())?);
    for cn in &cap_names {
        dargs.push(p.expr_var(cn.clone())?);
    }
    for an in &actor_names {
        dargs.push(p.expr_var(an.clone())?);
    }
    let call_disp = p.expr_call(disp_fn_name.to_string(), dargs)?;

    let st_v = p.fresh()?;
    let rh_v = p.fresh()?;
    let rb_v = p.fresh()?;
    let re_v = p.fresh()?;
    let t0 = p.expr_var(st_v.clone())?;
    let t1 = p.expr_var(rh_v.clone())?;
    let t2 = p.expr_var(rb_v.clone())?;
    let t3 = p.expr_var(re_v.clone())?;
    let tup = p.expr_tuple(vec![t0, t1, t2, t3])?;
    let res_ctor = p.copy_text("Response")?;
    let unpack_res = p.alloc_expr(Expr::Case {
        expr: call_disp,
        arms: vec![Arm {
            ctor: res_ctor,
            names: vec![st_v, rh_v, rb_v, re_v],
            body: tup,
        }],
    })?;
    let req_let = p.expr_let(req_v, full_req, unpack_res)?;
    let req_ctor2 = p.copy_text("Request")?;
    let unpack_req = p.alloc_expr(Expr::Case {
        expr: base_req,
        arms: vec![Arm {
            ctor: req_ctor2,
            names: vec![rm, rp, rq, ign1, ign2],
            body: req_let,
        }],
    })?;

    p.instances[wire_idx].fun.body = unpack_req;
    p.instances[wire_idx].body_set = true;
    Ok(())
}

fn emit_dispatch_fns(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    openapi_fn_idx: usize,
) -> LowerResult<()> {
    let req_src = lib_data_source(p, "Api", "Request")?;
    let res_src = lib_data_source(p, "Api", "Response")?;
    let req_ty = lower_type(p, req_src, None)?;
    let res_ty = lower_type(p, res_src, None)?;
    let text_ty = builtin_ty(p, "Text")?;
    let bytes_ty = builtin_ty(p, "Bytes")?;
    let openapi_fn_name = p.instances[openapi_fn_idx].fun.name.clone();

    let req_p = p.fresh()?;
    let mut route_params = vec![p.make_param(req_p.clone(), req_ty)?];
    let mut cap_vars = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        let cv = p.fresh()?;
        let cty = builtin_ty(p, cname)?;
        route_params.push(p.make_param(cv.clone(), cty)?);
        cap_vars.push(cv);
    }
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut actor_vars = Vec::with_capacity(api.actors.len());
    for _ in 0..api.actors.len() {
        let av = p.fresh()?;
        route_params.push(p.make_param(av.clone(), sim_ty)?);
        actor_vars.push(av);
    }
    let param_tys: Vec<TyId> = route_params.iter().map(|pm| pm.ty).collect();
    let route_fn_idx = new_generated_fn(p, api.module, ".%api.route", route_params, res_ty)?;

    let mut env = DispatchEnv {
        openapi_fn_name,
        mcp_fn_names: Vec::new(),
        req_ty,
        res_ty,
        text_ty,
        bytes_ty,
        req_var: req_p,
        req_method: p.fresh()?,
        req_path: p.fresh()?,
        req_body: p.fresh()?,
        cap_vars,
        actor_vars,
    };

    let mut route_fn_names = Vec::with_capacity(api.routes.len());
    for r in 0..api.routes.len() {
        route_fn_names.push(emit_single_route_fn(p, api, &env, r)?);
    }
    let mut mcp_fn_names = Vec::with_capacity(api.mcps.len());
    for m in 0..api.mcps.len() {
        mcp_fn_names.push(emit_single_mcp_fn(p, api, &env, m)?);
    }
    env.mcp_fn_names = mcp_fn_names;

    let first_next = emit_route_chunks(p, api, &env, &route_fn_names)?;
    let chunk0_end = api.routes.len().min(ROUTE_CHUNK_SIZE);
    let init_matched = p.fresh()?;
    let chain = build_route_chunk_chain(
        p,
        api,
        &env,
        0..chunk0_end,
        &route_fn_names,
        &init_matched,
        first_next.as_deref(),
    )?;
    let f_lit = p.expr_bool(false)?;
    let chain_let = p.expr_let(init_matched, f_lit, chain)?;
    let chain_let = dispatch_mcp_paths(p, api, &env, chain_let)?;
    let req_v = p.expr_var(env.req_var.clone())?;
    let ign2 = p.fresh()?;
    let ign3 = p.fresh()?;
    let req_ctor = p.copy_text("Request")?;
    let unpack = p.alloc_expr(Expr::Case {
        expr: req_v,
        arms: vec![Arm {
            ctor: req_ctor,
            names: vec![env.req_method, env.req_path, ign2, ign3, env.req_body],
            body: chain_let,
        }],
    })?;
    p.instances[route_fn_idx].fun.body = unpack;
    p.instances[route_fn_idx].body_set = true;

    let mut disp_params = Vec::with_capacity(param_tys.len());
    for &pty in &param_tys {
        let pn = p.fresh()?;
        disp_params.push(p.make_param(pn, pty)?);
    }
    let disp_param_names: Vec<String> = disp_params.iter().map(|pm| pm.name.clone()).collect();
    let disp_fn_idx = new_generated_fn(p, api.module, ".%api.dispatch", disp_params, res_ty)?;
    let route_fn_name = p.instances[route_fn_idx].fun.name.clone();

    let mut rcall_args = Vec::with_capacity(disp_param_names.len());
    for dn in &disp_param_names {
        rcall_args.push(p.expr_var(dn.clone())?);
    }
    let call_route = p.expr_call(route_fn_name, rcall_args)?;

    let disp_body = if let Some(ref cors) = api.cors {
        let dm = p.fresh()?;
        let dmv = p.expr_var(dm.clone())?;
        let opts = p.expr_text("OPTIONS")?;
        let cond = text_eq(p, text_ty, dmv, opts)?;
        let c1 = p.expr_text(cors)?;
        let pre = api_call(p, "cors_preflight", vec![c1])?;
        let c2 = p.expr_text(cors)?;
        let app = api_call(p, "apply_cors", vec![call_route, c2])?;
        let cors_if = p.expr_if(cond, pre, app)?;
        let req_v2 = p.expr_var(disp_param_names[0].clone())?;
        let mut names = vec![dm];
        for _ in 1..5 {
            names.push(p.fresh()?);
        }
        let req_ctor = p.copy_text("Request")?;
        p.alloc_expr(Expr::Case {
            expr: req_v2,
            arms: vec![Arm {
                ctor: req_ctor,
                names,
                body: cors_if,
            }],
        })?
    } else {
        call_route
    };
    p.instances[disp_fn_idx].fun.body = disp_body;
    p.instances[disp_fn_idx].body_set = true;
    let disp_fn_name = p.instances[disp_fn_idx].fun.name.clone();

    if !api.statics.is_empty() {
        let rf_ty = builtin_ty(p, "ReadFiles")?;
        let mut tparams = Vec::with_capacity(param_tys.len() + 1);
        let tp0 = p.fresh()?;
        let tp1 = p.fresh()?;
        tparams.push(p.make_param(tp0, param_tys[0])?);
        tparams.push(p.make_param(tp1, rf_ty)?);
        for &pty in param_tys.iter().skip(1) {
            let pn = p.fresh()?;
            tparams.push(p.make_param(pn, pty)?);
        }
        let tp_names: Vec<String> = tparams.iter().map(|pm| pm.name.clone()).collect();
        let test_fn_idx = new_generated_fn(p, api.module, ".%api.test_dispatch", tparams, res_ty)?;

        let mut fb_args = Vec::with_capacity(param_tys.len());
        fb_args.push(p.expr_var(tp_names[0].clone())?);
        for tn in tp_names.iter().skip(2) {
            fb_args.push(p.expr_var(tn.clone())?);
        }
        let mut static_chain = p.expr_call(disp_fn_name.clone(), fb_args)?;
        for st in api.statics.iter().rev() {
            let req_e = p.expr_var(tp_names[0].clone())?;
            let pref_e = p.expr_text(&st.prefix)?;
            let dir_e = p.expr_text(&st.dir)?;
            let rf_e = p.expr_var(tp_names[1].clone())?;
            let st_call = api_call(p, "serve_static_fake", vec![req_e, pref_e, dir_e, rf_e])?;
            let sres = p.fresh()?;
            let sres_v = p.expr_var(sres.clone())?;
            let some_body = if let Some(ref cors) = api.cors {
                let ce = p.expr_text(cors)?;
                api_call(p, "apply_cors", vec![sres_v, ce])?
            } else {
                sres_v
            };
            let none_ctor = p.copy_text("None")?;
            let some_ctor = p.copy_text("Some")?;
            static_chain = p.alloc_expr(Expr::Case {
                expr: st_call,
                arms: vec![
                    Arm {
                        ctor: none_ctor,
                        names: Vec::new(),
                        body: static_chain,
                    },
                    Arm {
                        ctor: some_ctor,
                        names: vec![sres],
                        body: some_body,
                    },
                ],
            })?;
        }

        let test_body = if let Some(ref cors) = api.cors {
            let tm = p.fresh()?;
            let tmv = p.expr_var(tm.clone())?;
            let opts = p.expr_text("OPTIONS")?;
            let cond = text_eq(p, text_ty, tmv, opts)?;
            let ce = p.expr_text(cors)?;
            let pre = api_call(p, "cors_preflight", vec![ce])?;
            let tcors_if = p.expr_if(cond, pre, static_chain)?;
            let req_e = p.expr_var(tp_names[0].clone())?;
            let mut names = vec![tm];
            for _ in 1..5 {
                names.push(p.fresh()?);
            }
            let req_ctor = p.copy_text("Request")?;
            p.alloc_expr(Expr::Case {
                expr: req_e,
                arms: vec![Arm {
                    ctor: req_ctor,
                    names,
                    body: tcors_if,
                }],
            })?
        } else {
            static_chain
        };
        p.instances[test_fn_idx].fun.body = test_body;
        p.instances[test_fn_idx].body_set = true;
    }

    emit_wire_fn(p, api, &disp_fn_name)
}

fn execute_matched_job(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    job: &CheckedApiJob,
    job_ret_ty: TyId,
    payload_bytes_var: &str,
    cap_vars: &[String],
    actor_vars: &[String],
) -> LowerResult<ExprId> {
    p.span = p.syntax_node(api.module, job.syntax).span;
    let bytes_ty = builtin_ty(p, "Bytes")?;
    let mut need_db = vec![false; api.sqlites.len()];
    for pm in job.params.iter().skip(1) {
        if pm.kind == ApiParamKind::SqliteDb {
            need_db[pm.index as usize] = true;
        }
    }
    let mut db_vars = vec![String::new(); api.sqlites.len()];
    for s in 0..api.sqlites.len() {
        if need_db[s] {
            db_vars[s] = p.fresh()?;
        }
    }
    let p0 = &job.params[0];
    let p0_st = p.source_type(p0.ty);
    let p0_is_bytes = p0_st.owner == TypeOwner::None && p0_st.name == "Bytes";
    let payload_var = if p0_is_bytes {
        payload_bytes_var.to_string()
    } else {
        p.fresh()?
    };
    let fn_sym = p.program.function(job.function).symbol;
    let fn_inst = lower_instance(p, fn_sym, &[], None, &[], fn_sym.module, 0)?;
    let fname = p.instances[fn_inst].fun.name.clone();
    let mut cargs = Vec::with_capacity(job.params.len());
    cargs.push(p.expr_var(payload_var.clone())?);
    for pm in job.params.iter().skip(1) {
        let vn = match pm.kind {
            ApiParamKind::SqliteDb => db_vars[pm.index as usize].clone(),
            ApiParamKind::Actor => actor_vars[pm.index as usize].clone(),
            _ => cap_vars[pm.index as usize].clone(),
        };
        cargs.push(p.expr_var(vn)?);
    }
    let call = p.expr_call(fname, cargs)?;

    let ok_ctor = p.copy_text("Ok")?;
    let err_ctor = p.copy_text("Error")?;
    let mut inner = match job.reply {
        ApiJobReplyKind::Unit => {
            let tmp = p.fresh()?;
            let u = p.expr_unit()?;
            let ok = p.expr_con(job_ret_ty, ok_ctor.clone(), vec![u])?;
            p.expr_let(tmp, call, ok)?
        }
        ApiJobReplyKind::ResultUnit => {
            let uvar = p.fresh()?;
            let evar = p.fresh()?;
            let uv = p.expr_var(uvar.clone())?;
            let ok_b = p.expr_con(job_ret_ty, ok_ctor.clone(), vec![uv])?;
            let Some(et) = job.error_text else {
                return p.refuse(ErrorCode::LowerUnfinished, "job missing error_text proof");
            };
            let ev = p.expr_var(evar.clone())?;
            let err_txt = lower_to_text(p, et, None, api.module, 0, ev)?;
            let err_b = p.expr_con(job_ret_ty, err_ctor.clone(), vec![err_txt])?;
            p.alloc_expr(Expr::Case {
                expr: call,
                arms: vec![
                    Arm {
                        ctor: ok_ctor.clone(),
                        names: vec![uvar],
                        body: ok_b,
                    },
                    Arm {
                        ctor: err_ctor.clone(),
                        names: vec![evar],
                        body: err_b,
                    },
                ],
            })?
        }
    };

    for slot in (0..api.sqlites.len()).rev() {
        if !need_db[slot] {
            continue;
        }
        let cap0 = p.expr_var(cap_vars[0].clone())?;
        let path_e = p.expr_text(&api.sqlites[slot].path)?;
        let opened = p.expr_prim(
            Prim::Io(IoOp::Nullary(CoreIoNullaryOp::SqliteOpen)),
            vec![cap0, path_e],
        )?;
        let derr = p.fresh()?;
        let dev = p.expr_var(derr.clone())?;
        let err_b = api_call(p, "sqlite_job_error", vec![dev])?;
        inner = p.alloc_expr(Expr::Case {
            expr: opened,
            arms: vec![
                Arm {
                    ctor: ok_ctor.clone(),
                    names: vec![db_vars[slot].clone()],
                    body: inner,
                },
                Arm {
                    ctor: err_ctor.clone(),
                    names: vec![derr],
                    body: err_b,
                },
            ],
        })?;
    }

    if p0_is_bytes {
        return Ok(inner);
    }

    let pbv = p.expr_var(payload_bytes_var.to_string())?;
    if let Some(pjson) = p0.json {
        let parsed = lower_json_decode_call(p, pjson, None, api.module, 0, bytes_ty, pbv, true)?;
        let perr = p.fresh()?;
        let pev = p.expr_var(perr.clone())?;
        let perr_b = api_call(p, "job_decode_error", vec![pev])?;
        return p.alloc_expr(Expr::Case {
            expr: parsed,
            arms: vec![
                Arm {
                    ctor: ok_ctor,
                    names: vec![payload_var],
                    body: inner,
                },
                Arm {
                    ctor: err_ctor,
                    names: vec![perr],
                    body: perr_b,
                },
            ],
        });
    }

    let parsed = api_call(p, "parse_job_payload_bytes", vec![pbv])?;
    let perr = p.fresh()?;
    let pev = p.expr_var(perr.clone())?;
    let perr_b = p.expr_con(job_ret_ty, err_ctor.clone(), vec![pev])?;
    p.alloc_expr(Expr::Case {
        expr: parsed,
        arms: vec![
            Arm {
                ctor: ok_ctor,
                names: vec![payload_var],
                body: inner,
            },
            Arm {
                ctor: err_ctor,
                names: vec![perr],
                body: perr_b,
            },
        ],
    })
}

fn emit_job_fn(p: &mut Lowering<'_>, api: &CheckedApi) -> LowerResult<()> {
    let unit_src = p.types_overlay.builtin("Unit");
    let text_src = p.types_overlay.builtin("Text");
    let res_src = p
        .types_overlay
        .builtin_applied("Result", vec![unit_src, text_src]);
    let text_ty = lower_type(p, text_src, None)?;
    let bytes_ty = builtin_ty(p, "Bytes")?;
    let job_ret_ty = lower_type(p, res_src, None)?;

    let p_name = p.fresh()?;
    let p_payload = p.fresh()?;
    let mut params = vec![
        p.make_param(p_name.clone(), text_ty)?,
        p.make_param(p_payload.clone(), bytes_ty)?,
    ];
    let mut cap_vars = Vec::with_capacity(api.capabilities.len());
    for cname in &api.capabilities {
        let v = p.fresh()?;
        let ty = builtin_ty(p, cname)?;
        params.push(p.make_param(v.clone(), ty)?);
        cap_vars.push(v);
    }
    let sim_ty = builtin_ty(p, "Simulation")?;
    let mut actor_vars = Vec::with_capacity(api.actors.len());
    for _ in 0..api.actors.len() {
        let v = p.fresh()?;
        params.push(p.make_param(v.clone(), sim_ty)?);
        actor_vars.push(v);
    }

    let job_idx = new_generated_fn(p, api.module, ".%api.job", params, job_ret_ty)?;
    let pn0 = p.expr_var(p_name.clone())?;
    let mut chain = api_call(p, "unknown_job_error", vec![pn0])?;
    for job in api.jobs.iter().rev() {
        let pnv = p.expr_var(p_name.clone())?;
        let jname = p.expr_text(&job.name)?;
        let cond = text_eq(p, text_ty, pnv, jname)?;
        let then_ =
            execute_matched_job(p, api, job, job_ret_ty, &p_payload, &cap_vars, &actor_vars)?;
        chain = p.expr_if(cond, then_, chain)?;
    }
    p.instances[job_idx].fun.body = chain;
    p.instances[job_idx].body_set = true;
    Ok(())
}

const fn auth_mode_str(mode: ApiAuthMode) -> &'static str {
    match mode {
        ApiAuthMode::None => "none",
        ApiAuthMode::Optional => "optional",
        ApiAuthMode::Required => "required",
    }
}

fn emit_routes_fn(p: &mut Lowering<'_>, api: &CheckedApi) -> LowerResult<usize> {
    let text_ty = builtin_ty(p, "Text")?;
    let rs_src = lib_data_source(p, "Api", "RouteSpec")?;
    let rs_ty = lower_type(p, rs_src, None)?;
    let _ = lower_ctors(p, rs_ty)?;
    let list_rs_src = p.types_overlay.builtin_applied("List", vec![rs_src]);
    let list_rs_ty = lower_type(p, list_rs_src, None)?;
    let fn_idx = new_generated_fn(p, api.module, ".%api.routes", Vec::new(), list_rs_ty)?;

    let mut job_items = Vec::with_capacity(api.jobs.len());
    for job in &api.jobs {
        job_items.push(p.expr_text(&job.name)?);
    }
    let jobs_list = p.expr_lit_list(text_ty, job_items)?;
    let jobs_var = p.fresh()?;

    let rs_ctor = p.copy_text("RouteSpec")?;
    let mut route_items = Vec::with_capacity(api.routes.len());
    for route in &api.routes {
        let method_e = p.expr_text(method_upper(route.method))?;
        let path_e = p.expr_text(&route.path)?;
        let auth_e = p.expr_text(auth_mode_str(route.auth_mode))?;
        let has_body = route.params.iter().any(|pm| pm.kind == ApiParamKind::Body);
        let has_body_e = p.expr_bool(has_body)?;
        let jobs_ref = p.expr_var(jobs_var.clone())?;
        route_items.push(p.expr_con(
            rs_ty,
            rs_ctor.clone(),
            vec![method_e, path_e, auth_e, has_body_e, jobs_ref],
        )?);
    }
    let routes_list = p.expr_lit_list(rs_ty, route_items)?;
    let body = p.expr_let(jobs_var, jobs_list, routes_list)?;
    p.instances[fn_idx].fun.body = body;
    p.instances[fn_idx].body_set = true;
    Ok(fn_idx)
}

/// Lowers every HTTP `api` block in the checked program.
pub(crate) fn lower_apis(p: &mut Lowering<'_>) -> LowerResult<()> {
    let apis = p.program.apis.clone();
    for api in &apis {
        p.span = p.syntax_node(api.module, api.syntax).span;
        let oa = emit_openapi_fn(p, api)?;
        let _ = emit_routes_fn(p, api)?;
        emit_dispatch_fns(p, api, oa)?;
        emit_job_fn(p, api)?;
    }
    Ok(())
}

fn default_fake_cap(p: &mut Lowering<'_>, cap_name: &str) -> LowerResult<ExprId> {
    let text_ty = builtin_ty(p, "Text")?;
    match cap_name {
        "Sqlite" => p.expr_prim(
            Prim::Io(IoOp::Nullary(CoreIoNullaryOp::SqliteFake)),
            Vec::new(),
        ),
        "Console" => p.expr_prim(
            Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ConsoleFake)),
            Vec::new(),
        ),
        "Random" => {
            let z = p.expr_int(0)?;
            p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::RandomSeeded)),
                vec![z],
            )
        }
        "SecureRandom" => {
            let z = p.expr_int(0)?;
            p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::SecureRandomSeeded)),
                vec![z],
            )
        }
        "Clock" => {
            p.charge_alloc(1, 40, 8)?;
            let digits = p.copy_text("1767225600000000")?;
            let tlit = p.alloc_expr(Expr::Lit(Lit::Time(CoreInteger {
                digits,
                negative: false,
            })))?;
            p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ClockFixed)),
                vec![tlit],
            )
        }
        "Env" => {
            let emap = p.expr_lit_map(text_ty, text_ty, Vec::new())?;
            p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::EnvOf)), vec![emap])
        }
        "Files" | "ReadFiles" => {
            let emap = p.expr_lit_map(text_ty, text_ty, Vec::new())?;
            let files = p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::FilesInMemory)),
                vec![emap],
            )?;
            if cap_name == "Files" {
                Ok(files)
            } else {
                p.expr_prim(
                    Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)),
                    vec![files],
                )
            }
        }
        "Command" => {
            let bytes_ty = builtin_ty(p, "Bytes")?;
            let emap = p.expr_lit_map(bytes_ty, bytes_ty, Vec::new())?;
            p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::CommandFake)),
                vec![emap],
            )
        }
        _ => {
            let bytes_src = p.types_overlay.builtin("Bytes");
            let inner_src = p
                .types_overlay
                .builtin_applied("Map", vec![bytes_src, bytes_src]);
            let inner_ty = lower_type(p, inner_src, None)?;
            let enet = p.expr_lit_map(text_ty, inner_ty, Vec::new())?;
            p.expr_prim(
                Prim::Io(IoOp::Nullary(CoreIoNullaryOp::NetworkFake)),
                vec![enet],
            )
        }
    }
}

fn default_fake_actor(p: &mut Lowering<'_>, service_index: u32) -> LowerResult<ExprId> {
    p.charge_alloc(1, 40, 8)?;
    let digits = p.copy_text("1767225600000000")?;
    let tlit = p.alloc_expr(Expr::Lit(Lit::Time(CoreInteger {
        digits,
        negative: false,
    })))?;
    let desc = p.number_text(u64::from(service_index))?;
    p.expr_prim(
        Prim::Sim(SimOp::Start {
            descriptor: CoreNatural { digits: desc },
        }),
        vec![tlit],
    )
}

fn start_jobs_result(
    p: &mut Lowering<'_>,
    api: &CheckedApi,
    vars: &[String],
) -> LowerResult<ExprId> {
    let unit_src = p.types_overlay.builtin("Unit");
    let text_src = p.types_overlay.builtin("Text");
    let res_src = p
        .types_overlay
        .builtin_applied("Result", vec![unit_src, text_src]);
    let ret_ty = lower_type(p, res_src, None)?;
    let mod_name = p.module_name(api.module).to_string();
    let unit = p.expr_unit()?;
    let ok = p.copy_text("Ok")?;
    let mut rest = p.expr_con(ret_ty, ok, vec![unit])?;
    for job in api.jobs.iter().rev().filter(|job| job.on_start) {
        let callee = p.concat_text(&mod_name, ".%api.job", "")?;
        let null_text = p.expr_text("null")?;
        let null_bytes = p.expr_prim(Prim::Text(CoreTextOp::Bytes), vec![null_text])?;
        let mut args = vec![p.expr_text(&job.name)?, null_bytes];
        for var in vars {
            args.push(p.expr_var(var.clone())?);
        }
        let ran = p.expr_call(callee, args)?;
        let name = p.expr_text(&job.name)?;
        let reason = p.fresh()?;
        let reason_e = p.expr_var(reason.clone())?;
        let failed = api_call(p, "start_error", vec![name, reason_e])?;
        rest = result_case(p, ran, rest, reason, failed)?;
    }
    Ok(rest)
}

fn result_case(
    p: &mut Lowering<'_>,
    expr: ExprId,
    ok_body: ExprId,
    error_name: String,
    error_body: ExprId,
) -> LowerResult<ExprId> {
    let arms = vec![
        Arm {
            ctor: p.copy_text("Ok")?,
            names: vec![p.fresh()?],
            body: ok_body,
        },
        Arm {
            ctor: p.copy_text("Error")?,
            names: vec![error_name],
            body: error_body,
        },
    ];
    p.alloc_expr(Expr::Case { expr, arms })
}

fn after_start(p: &mut Lowering<'_>, started: ExprId, body: ExprId) -> LowerResult<ExprId> {
    let reason = p.fresh()?;
    let reason_e = p.expr_var(reason.clone())?;
    let failed = api_call(p, "start_failed", vec![reason_e])?;
    result_case(p, started, body, reason, failed)
}

pub(crate) fn lower_apitest_send(
    p: &mut Lowering<'_>,
    api_index: usize,
    args: Vec<ExprId>,
    arg_types: &[TypeId],
) -> LowerResult<ExprId> {
    let api = p.program.apis[api_index].clone();
    let supplied = args.len() - 1;
    let mut sup_vars = Vec::with_capacity(supplied);
    for _ in 0..supplied {
        sup_vars.push(p.fresh()?);
    }
    let req_var = p.fresh()?;
    let has_static = !api.statics.is_empty();
    let mod_name = p.module_name(api.module).to_string();
    let suffix = if has_static {
        ".%api.test_dispatch"
    } else {
        ".%api.dispatch"
    };
    let callee = p.concat_text(&mod_name, suffix, "")?;
    let has_start = api.jobs.iter().any(|job| job.on_start);
    let mut binds: Vec<(String, ExprId)> = Vec::new();

    let mut call_args =
        Vec::with_capacity(1 + usize::from(has_static) + api.capabilities.len() + api.actors.len());
    call_args.push(p.expr_var(req_var.clone())?);

    if has_static {
        let mut st_files = None;
        for i in 0..supplied {
            let st = p.source_type(arg_types[1 + i]);
            if st.owner == TypeOwner::None && st.name == "ReadFiles" {
                st_files = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        if st_files.is_none() {
            for i in 0..supplied {
                let st = p.source_type(arg_types[1 + i]);
                if st.owner == TypeOwner::None && st.name == "Files" {
                    let fv = p.expr_var(sup_vars[i].clone())?;
                    st_files = Some(
                        p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)), vec![fv])?,
                    );
                    break;
                }
            }
        }
        let chosen = match st_files {
            Some(e) => e,
            None => default_fake_cap(p, "ReadFiles")?,
        };
        call_args.push(chosen);
    }

    for wanted in &api.capabilities {
        let mut chosen = None;
        for i in 0..supplied {
            let st = p.source_type(arg_types[1 + i]);
            if st.owner == TypeOwner::None && st.name == *wanted {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        if chosen.is_none() && wanted == "ReadFiles" {
            for i in 0..supplied {
                let st = p.source_type(arg_types[1 + i]);
                if st.owner == TypeOwner::None && st.name == "Files" {
                    let fv = p.expr_var(sup_vars[i].clone())?;
                    chosen = Some(
                        p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)), vec![fv])?,
                    );
                    break;
                }
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_cap(p, wanted)?,
        };
        let e = if has_start {
            binds.push((p.fresh()?, e));
            p.expr_var(binds[binds.len() - 1].0.clone())?
        } else {
            e
        };
        call_args.push(e);
    }

    for act in &api.actors {
        let wanted_owner = p.source_type(act.ty).owner;
        let mut chosen = None;
        for i in 0..supplied {
            if p.source_type(arg_types[1 + i]).owner == wanted_owner {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_actor(p, act.service_index.0)?,
        };
        let e = if has_start {
            binds.push((p.fresh()?, e));
            p.expr_var(binds[binds.len() - 1].0.clone())?
        } else {
            e
        };
        call_args.push(e);
    }

    let mut body = p.expr_call(callee, call_args)?;
    if has_start {
        let vars: Vec<String> = binds.iter().map(|(var, _)| var.clone()).collect();
        let started = start_jobs_result(p, &api, &vars)?;
        body = after_start(p, started, body)?;
    }
    for (var, e) in binds.into_iter().rev() {
        body = p.expr_let(var, e, body)?;
    }
    for i in (0..supplied).rev() {
        body = p.expr_let(sup_vars[i].clone(), args[1 + i], body)?;
    }
    p.expr_let(req_var, args[0], body)
}

pub(crate) fn lower_apitest_run_job(
    p: &mut Lowering<'_>,
    api_index: usize,
    args: Vec<ExprId>,
    arg_types: &[TypeId],
) -> LowerResult<ExprId> {
    let api = p.program.apis[api_index].clone();
    let supplied = args.len() - 2;
    let mut sup_vars = Vec::with_capacity(supplied);
    for _ in 0..supplied {
        sup_vars.push(p.fresh()?);
    }
    let name_var = p.fresh()?;
    let payload_var = p.fresh()?;
    let pv = p.expr_var(payload_var.clone())?;
    let payload_bytes = api_call(p, "encode_job_payload_bytes", vec![pv])?;

    let mod_name = p.module_name(api.module).to_string();
    let callee = p.concat_text(&mod_name, ".%api.job", "")?;
    let mut call_args = Vec::with_capacity(2 + api.capabilities.len() + api.actors.len());
    call_args.push(p.expr_var(name_var.clone())?);
    call_args.push(payload_bytes);

    for wanted in &api.capabilities {
        let mut chosen = None;
        for i in 0..supplied {
            let st = p.source_type(arg_types[2 + i]);
            if st.owner == TypeOwner::None && st.name == *wanted {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        if chosen.is_none() && wanted == "ReadFiles" {
            for i in 0..supplied {
                let st = p.source_type(arg_types[2 + i]);
                if st.owner == TypeOwner::None && st.name == "Files" {
                    let fv = p.expr_var(sup_vars[i].clone())?;
                    chosen = Some(
                        p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)), vec![fv])?,
                    );
                    break;
                }
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_cap(p, wanted)?,
        };
        call_args.push(e);
    }

    for act in &api.actors {
        let wanted_owner = p.source_type(act.ty).owner;
        let mut chosen = None;
        for i in 0..supplied {
            if p.source_type(arg_types[2 + i]).owner == wanted_owner {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_actor(p, act.service_index.0)?,
        };
        call_args.push(e);
    }

    let mut body = p.expr_call(callee, call_args)?;
    for i in (0..supplied).rev() {
        body = p.expr_let(sup_vars[i].clone(), args[2 + i], body)?;
    }
    body = p.expr_let(payload_var, args[1], body)?;
    p.expr_let(name_var, args[0], body)
}

fn alloc_named_closure(
    p: &mut Lowering<'_>,
    caller_name: &str,
    params: Vec<Param>,
    body: ExprId,
) -> LowerResult<ExprId> {
    let lam = p.alloc_expr(Expr::Lam { params, body })?;
    let serial = p.serial;
    p.serial += 1;
    let num = p.number_text(serial)?;
    let cname = p.concat_text(caller_name, ".fn.", &num)?;
    p.set_closure(lam, cname);
    Ok(lam)
}

pub(crate) fn lower_apitest_start(
    p: &mut Lowering<'_>,
    api_index: usize,
    args: Vec<ExprId>,
    arg_types: &[TypeId],
    caller_name: &str,
) -> LowerResult<ExprId> {
    let api = p.program.apis[api_index].clone();
    let supplied = args.len();
    let mut sup_vars = Vec::with_capacity(supplied);
    for _ in 0..supplied {
        sup_vars.push(p.fresh()?);
    }

    let has_static = !api.statics.is_empty();
    let mut static_files_var: Option<(String, ExprId)> = None;
    if has_static {
        let mut st_files = None;
        for i in 0..supplied {
            let st = p.source_type(arg_types[i]);
            if st.owner == TypeOwner::None && st.name == "ReadFiles" {
                st_files = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        if st_files.is_none() {
            for i in 0..supplied {
                let st = p.source_type(arg_types[i]);
                if st.owner == TypeOwner::None && st.name == "Files" {
                    let fv = p.expr_var(sup_vars[i].clone())?;
                    st_files = Some(
                        p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)), vec![fv])?,
                    );
                    break;
                }
            }
        }
        let chosen = match st_files {
            Some(e) => e,
            None => default_fake_cap(p, "ReadFiles")?,
        };
        static_files_var = Some((p.fresh()?, chosen));
    }

    let mut cap_bindings: Vec<(String, ExprId)> = Vec::with_capacity(api.capabilities.len());
    for wanted in &api.capabilities {
        let mut chosen = None;
        for i in 0..supplied {
            let st = p.source_type(arg_types[i]);
            if st.owner == TypeOwner::None && st.name == *wanted {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        if chosen.is_none() && wanted == "ReadFiles" {
            for i in 0..supplied {
                let st = p.source_type(arg_types[i]);
                if st.owner == TypeOwner::None && st.name == "Files" {
                    let fv = p.expr_var(sup_vars[i].clone())?;
                    chosen = Some(
                        p.expr_prim(Prim::Io(IoOp::Nullary(CoreIoNullaryOp::ReadOnly)), vec![fv])?,
                    );
                    break;
                }
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_cap(p, wanted)?,
        };
        cap_bindings.push((p.fresh()?, e));
    }

    let mut actor_bindings: Vec<(String, ExprId)> = Vec::with_capacity(api.actors.len());
    for act in &api.actors {
        let wanted_owner = p.source_type(act.ty).owner;
        let mut chosen = None;
        for i in 0..supplied {
            if p.source_type(arg_types[i]).owner == wanted_owner {
                chosen = Some(p.expr_var(sup_vars[i].clone())?);
                break;
            }
        }
        let e = match chosen {
            Some(e) => e,
            None => default_fake_actor(p, act.service_index.0)?,
        };
        actor_bindings.push((p.fresh()?, e));
    }

    let mod_name = p.module_name(api.module).to_string();
    let req_src = lib_data_source(p, "Api", "Request")?;
    let req_ty = lower_type(p, req_src, None)?;
    let json_src = lib_data_source(p, "Json", "Json")?;
    let json_ty = lower_type(p, json_src, None)?;
    let text_ty = builtin_ty(p, "Text")?;

    // 0: send(req) -> Response
    let req_var = p.fresh()?;
    let req_param = p.make_param(req_var.clone(), req_ty)?;
    let dispatch_suffix = if has_static {
        ".%api.test_dispatch"
    } else {
        ".%api.dispatch"
    };
    let dispatch_callee = p.concat_text(&mod_name, dispatch_suffix, "")?;
    let mut dispatch_args =
        Vec::with_capacity(1 + usize::from(has_static) + cap_bindings.len() + actor_bindings.len());
    dispatch_args.push(p.expr_var(req_var)?);
    if let Some((ref sf_var, _)) = static_files_var {
        dispatch_args.push(p.expr_var(sf_var.clone())?);
    }
    for (cv, _) in &cap_bindings {
        dispatch_args.push(p.expr_var(cv.clone())?);
    }
    for (av, _) in &actor_bindings {
        dispatch_args.push(p.expr_var(av.clone())?);
    }
    let mut send_body = p.expr_call(dispatch_callee, dispatch_args)?;
    let started_var = p.fresh()?;
    let has_start = api.jobs.iter().any(|job| job.on_start);
    if has_start {
        let started = p.expr_var(started_var.clone())?;
        send_body = after_start(p, started, send_body)?;
    }
    let send_lam = alloc_named_closure(p, caller_name, vec![req_param], send_body)?;

    // 1: run_job(name, payload) -> Result(Unit, Text)
    let jname_var = p.fresh()?;
    let jpayload_var = p.fresh()?;
    let jname_param = p.make_param(jname_var.clone(), text_ty)?;
    let jpayload_param = p.make_param(jpayload_var.clone(), json_ty)?;
    let jpv = p.expr_var(jpayload_var)?;
    let jpayload_bytes = api_call(p, "encode_job_payload_bytes", vec![jpv])?;
    let job_callee = p.concat_text(&mod_name, ".%api.job", "")?;
    let mut job_args = Vec::with_capacity(2 + cap_bindings.len() + actor_bindings.len());
    job_args.push(p.expr_var(jname_var)?);
    job_args.push(jpayload_bytes);
    for (cv, _) in &cap_bindings {
        job_args.push(p.expr_var(cv.clone())?);
    }
    for (av, _) in &actor_bindings {
        job_args.push(p.expr_var(av.clone())?);
    }
    let job_body = p.expr_call(job_callee, job_args)?;
    let job_lam = alloc_named_closure(p, caller_name, vec![jname_param, jpayload_param], job_body)?;

    // 2: routes() -> List(RouteSpec)
    let routes_callee = p.concat_text(&mod_name, ".%api.routes", "")?;
    let routes_body = p.expr_call(routes_callee, Vec::new())?;
    let routes_lam = alloc_named_closure(p, caller_name, Vec::new(), routes_body)?;

    // 3: openapi_json() -> Text
    let openapi_callee = p.concat_text(&mod_name, ".%api.openapi", "")?;
    let openapi_body = p.expr_call(openapi_callee, Vec::new())?;
    let openapi_lam = alloc_named_closure(p, caller_name, Vec::new(), openapi_body)?;

    let mut out = p.expr_tuple(vec![send_lam, job_lam, routes_lam, openapi_lam])?;
    if has_start {
        let vars: Vec<String> = cap_bindings
            .iter()
            .chain(&actor_bindings)
            .map(|(var, _)| var.clone())
            .collect();
        let started = start_jobs_result(p, &api, &vars)?;
        out = p.expr_let(started_var, started, out)?;
    }
    for (av, ae) in actor_bindings.into_iter().rev() {
        out = p.expr_let(av, ae, out)?;
    }
    for (cv, ce) in cap_bindings.into_iter().rev() {
        out = p.expr_let(cv, ce, out)?;
    }
    if let Some((sf_var, sf_expr)) = static_files_var {
        out = p.expr_let(sf_var, sf_expr, out)?;
    }
    for i in (0..supplied).rev() {
        out = p.expr_let(sup_vars[i].clone(), args[i], out)?;
    }
    Ok(out)
}

pub(crate) fn lower_apitest_mcp_call(
    p: &mut Lowering<'_>,
    app_expr: ExprId,
    path_expr: ExprId,
    tool_expr: ExprId,
    args_expr: ExprId,
) -> LowerResult<ExprId> {
    let app_var = p.fresh()?;
    let path_var = p.fresh()?;
    let tool_var = p.fresh()?;
    let args_var = p.fresh()?;
    let send_fn_var = p.fresh()?;
    let init_res_var = p.fresh()?;

    let av = p.expr_var(app_var.clone())?;
    let send_fn = p.expr_proj(av, 0)?;

    let pv1 = p.expr_var(path_var.clone())?;
    let init_req = api_call(p, "make_mcp_init_request", vec![pv1])?;
    let sv1 = p.expr_var(send_fn_var.clone())?;
    p.charge_alloc(1, 8, 8)?;
    let init_call = p.alloc_expr(Expr::App {
        func: sv1,
        args: vec![init_req],
    })?;

    let ir1 = p.expr_var(init_res_var.clone())?;
    let is_ok = api_call(p, "ok?", vec![ir1])?;
    let ir2 = p.expr_var(init_res_var.clone())?;
    let pv2 = p.expr_var(path_var.clone())?;
    let tv = p.expr_var(tool_var.clone())?;
    let argsv = p.expr_var(args_var.clone())?;
    let call_req = api_call(p, "make_mcp_call_request", vec![ir2, pv2, tv, argsv])?;
    let sv2 = p.expr_var(send_fn_var.clone())?;
    p.charge_alloc(1, 8, 8)?;
    let tool_call = p.alloc_expr(Expr::App {
        func: sv2,
        args: vec![call_req],
    })?;
    let ir3 = p.expr_var(init_res_var.clone())?;
    let branch = p.expr_if(is_ok, tool_call, ir3)?;

    let e1 = p.expr_let(init_res_var, init_call, branch)?;
    let e2 = p.expr_let(send_fn_var, send_fn, e1)?;
    let e3 = p.expr_let(args_var, args_expr, e2)?;
    let e4 = p.expr_let(tool_var, tool_expr, e3)?;
    let e5 = p.expr_let(path_var, path_expr, e4)?;
    p.expr_let(app_var, app_expr, e5)
}
