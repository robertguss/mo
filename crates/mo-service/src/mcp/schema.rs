use std::collections::HashMap;

use mo_bytecode::{BytecodeFile, ServiceDef, ServiceShape, ServiceTool, TypeField, TypeKind};

use crate::json::JsonValue;

use super::jsonrpc::rpc_result;

#[derive(Debug, Clone)]
pub struct PreparedCatalog {
    pub tool_names: Vec<String>,
    pub tools: Vec<JsonValue>,
    pub sizes: Vec<usize>,
    pub image_key: String,
    pub response_bytes: usize,
}

impl PreparedCatalog {
    pub fn prepare_service(
        file: &BytecodeFile,
        service_idx: u32,
        response_bytes: usize,
    ) -> Option<Self> {
        let service = file.services.get(service_idx as usize)?;
        let image_key = service_image_key(file, service_idx);
        let mut tool_names = Vec::with_capacity(service.tools.len());
        let mut tools = Vec::with_capacity(service.tools.len());
        for tool in &service.tools {
            let name = file.string(tool.name);
            if name.starts_with('%') {
                continue;
            }
            tool_names.push(name.to_string());
            tools.push(build_tool_schema(file, service, tool)?);
        }
        Self::finish(tool_names, tools, image_key, response_bytes)
    }

    pub fn prepare_admin(
        file: &BytecodeFile,
        service_idx: u32,
        response_bytes: usize,
        tool_names: Vec<String>,
        tools: Vec<JsonValue>,
    ) -> Option<Self> {
        let image_key = service_image_key(file, service_idx);
        Self::finish(tool_names, tools, image_key, response_bytes)
    }

    fn finish(
        tool_names: Vec<String>,
        tools: Vec<JsonValue>,
        image_key: String,
        response_bytes: usize,
    ) -> Option<Self> {
        if image_key.len() != 16
            || !image_key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let max_id_bytes = 2 + 128 * 6;
        let mut sizes = Vec::with_capacity(tools.len());
        for (i, tool) in tools.iter().enumerate() {
            let size = tool.compact_byte_len();
            let next = (i + 1 < tools.len()).then_some(i + 1);
            if page_size(max_id_bytes, &image_key, next, 1, size) > response_bytes {
                return None;
            }
            sizes.push(size);
        }
        Some(Self {
            tool_names,
            tools,
            sizes,
            image_key,
            response_bytes,
        })
    }

    #[must_use]
    pub fn page(&self, start: usize, id: &JsonValue) -> Option<JsonValue> {
        if start == 0 && self.tools.is_empty() {
            let empty = rpc_result(id.clone(), page_result(Vec::new(), &self.image_key, None));
            return (empty.compact_byte_len() <= self.response_bytes).then_some(empty);
        }
        if start >= self.tools.len() {
            return None;
        }
        let id_bytes = id.compact_byte_len();
        let mut items = Vec::new();
        let mut bytes = 0usize;
        let mut after = start;
        for i in start..self.tools.len() {
            if i - start >= 32 {
                break;
            }
            let size = self.sizes[i];
            let next = (i + 1 < self.tools.len()).then_some(i + 1);
            if page_size(id_bytes, &self.image_key, next, i - start + 1, bytes + size)
                > self.response_bytes
            {
                break;
            }
            items.push(self.tools[i].clone());
            bytes += size;
            after = i + 1;
        }
        if after == start {
            return None;
        }
        let next = (after < self.tools.len()).then_some(after);
        Some(rpc_result(
            id.clone(),
            page_result(items, &self.image_key, next),
        ))
    }
}

#[must_use]
pub fn service_image_key(file: &BytecodeFile, service_idx: u32) -> String {
    let key = file.program_checksum ^ (u64::from(service_idx) << 32);
    format!("{key:016x}")
}

fn page_size(id_bytes: usize, key: &str, next: Option<usize>, count: usize, bytes: usize) -> usize {
    let base = rpc_result(JsonValue::Null, page_result(Vec::new(), key, next)).compact_byte_len();
    base - 4 + id_bytes + bytes + count - 1
}

fn page_result(tools: Vec<JsonValue>, key: &str, next: Option<usize>) -> JsonValue {
    let mut entries = vec![("tools".to_string(), JsonValue::Array(tools))];
    if let Some(index) = next {
        entries.push((
            "nextCursor".to_string(),
            JsonValue::String(format!("{index}.{key}")),
        ));
    }
    JsonValue::Object(entries)
}

#[derive(Default)]
struct Defs {
    names: HashMap<u32, String>,
    order: Vec<String>,
    schemas: HashMap<String, JsonValue>,
}

fn exact_object(fields: Vec<(String, JsonValue)>) -> JsonValue {
    let mut properties = Vec::with_capacity(fields.len());
    let mut required = Vec::with_capacity(fields.len());
    for (name, schema) in fields {
        required.push(JsonValue::String(name.clone()));
        properties.push((name, schema));
    }
    JsonValue::Object(vec![
        ("type".to_string(), JsonValue::string("object")),
        ("properties".to_string(), JsonValue::Object(properties)),
        ("required".to_string(), JsonValue::Array(required)),
        ("additionalProperties".to_string(), JsonValue::Bool(false)),
    ])
}

fn typed(name: &str) -> JsonValue {
    JsonValue::Object(vec![("type".to_string(), JsonValue::string(name))])
}

fn patterned(pattern: &str) -> JsonValue {
    JsonValue::Object(vec![
        ("type".to_string(), JsonValue::string("string")),
        ("pattern".to_string(), JsonValue::string(pattern)),
    ])
}

fn integer_schema() -> JsonValue {
    patterned("^-?[0-9]+$")
}

fn byte_schema() -> JsonValue {
    JsonValue::Object(vec![
        ("type".to_string(), JsonValue::string("integer")),
        ("minimum".to_string(), JsonValue::int(0)),
        ("maximum".to_string(), JsonValue::int(255)),
    ])
}

fn array_schema(item: JsonValue) -> JsonValue {
    JsonValue::Object(vec![
        ("type".to_string(), JsonValue::string("array")),
        ("items".to_string(), item),
    ])
}

fn tuple_schema(items: Vec<JsonValue>) -> JsonValue {
    let count = items.len() as i64;
    let mut entries = vec![
        ("type".to_string(), JsonValue::string("array")),
        ("minItems".to_string(), JsonValue::int(count)),
        ("maxItems".to_string(), JsonValue::int(count)),
        ("items".to_string(), JsonValue::Bool(false)),
    ];
    if !items.is_empty() {
        entries.push(("prefixItems".to_string(), JsonValue::Array(items)));
    }
    JsonValue::Object(entries)
}

fn const_schema(value: &str) -> JsonValue {
    JsonValue::Object(vec![("const".to_string(), JsonValue::string(value))])
}

fn enum_schema(values: &[&str]) -> JsonValue {
    JsonValue::Object(vec![(
        "enum".to_string(),
        JsonValue::Array(values.iter().map(|&v| JsonValue::string(v)).collect()),
    )])
}

fn find_shape(service: &ServiceDef, ty: u32) -> Option<&ServiceShape> {
    service
        .shapes
        .binary_search_by_key(&ty, |s| s.ty)
        .ok()
        .map(|i| &service.shapes[i])
}

fn schema_for_fields(
    file: &BytecodeFile,
    service: &ServiceDef,
    members: &[TypeField],
    defs: &mut Defs,
) -> Option<JsonValue> {
    let mut props = Vec::with_capacity(members.len());
    for f in members {
        let name = f.name.as_deref().unwrap_or("").to_string();
        props.push((name, schema_at(file, service, f.ty, defs)?));
    }
    Some(exact_object(props))
}

fn schema_at(
    file: &BytecodeFile,
    service: &ServiceDef,
    ty: u32,
    defs: &mut Defs,
) -> Option<JsonValue> {
    let t = file.types.get(ty);
    if matches!(t.kind, TypeKind::Record | TypeKind::Choice) {
        if let Some(existing) = defs.names.get(&ty) {
            return Some(JsonValue::Object(vec![(
                "$ref".to_string(),
                JsonValue::String(format!("#/$defs/{existing}")),
            )]));
        }
        let name = format!("t{}", defs.names.len());
        defs.names.insert(ty, name.clone());
        defs.order.push(name.clone());
        let body = schema_nominal(file, service, ty, defs)?;
        defs.schemas.insert(name.clone(), body);
        return Some(JsonValue::Object(vec![(
            "$ref".to_string(),
            JsonValue::String(format!("#/$defs/{name}")),
        )]));
    }
    match t.kind {
        TypeKind::Unit => Some(typed("null")),
        TypeKind::Bool => Some(typed("boolean")),
        TypeKind::Byte => Some(byte_schema()),
        TypeKind::Int | TypeKind::BigInt | TypeKind::Duration => Some(integer_schema()),
        TypeKind::Float => Some(patterned(
            "^(-?[0-9]+(\\.[0-9]+)?([eE][+-]?[0-9]+)?|nan|inf|-inf)$",
        )),
        TypeKind::Decimal => Some(patterned("^-?[0-9]+(\\.[0-9]{1,18})?$")),
        TypeKind::Char => Some(JsonValue::Object(vec![
            ("type".to_string(), JsonValue::string("string")),
            ("minLength".to_string(), JsonValue::int(1)),
            ("maxLength".to_string(), JsonValue::int(1)),
        ])),
        TypeKind::Time => Some(JsonValue::Object(vec![
            ("type".to_string(), JsonValue::string("string")),
            ("format".to_string(), JsonValue::string("date-time")),
            (
                "pattern".to_string(),
                JsonValue::string(
                    "^[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}(\\.[0-9]{1,6})?([Zz]|[+-][0-9]{2}:[0-9]{2})$",
                ),
            ),
        ])),
        TypeKind::Text => Some(typed("string")),
        TypeKind::Bytes => Some(array_schema(byte_schema())),
        TypeKind::Range => Some(exact_object(vec![
            ("start".to_string(), integer_schema()),
            ("end".to_string(), integer_schema()),
        ])),
        TypeKind::Tuple => {
            let mut items = Vec::with_capacity(t.parameters.len());
            for &p in &t.parameters {
                items.push(schema_at(file, service, p, defs)?);
            }
            Some(tuple_schema(items))
        }
        TypeKind::List | TypeKind::Set => {
            let item = schema_at(file, service, t.parameters[0], defs)?;
            Some(array_schema(item))
        }
        TypeKind::Map => {
            let k = schema_at(file, service, t.parameters[0], defs)?;
            let v = schema_at(file, service, t.parameters[1], defs)?;
            Some(array_schema(tuple_schema(vec![k, v])))
        }
        TypeKind::Record | TypeKind::Choice => None,
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => None,
    }
}

fn schema_nominal(
    file: &BytecodeFile,
    service: &ServiceDef,
    ty: u32,
    defs: &mut Defs,
) -> Option<JsonValue> {
    let shape = find_shape(service, ty)?;
    let t = file.types.get(ty);
    if shape.is_struct {
        let src_fields = if t.kind == TypeKind::Record {
            &t.fields
        } else {
            &t.cases.first()?.fields
        };
        return schema_for_fields(file, service, src_fields, defs);
    }
    let mut branches = Vec::with_capacity(t.cases.len());
    for (i, c) in t.cases.iter().enumerate() {
        let mut props = vec![("case".to_string(), const_schema(&c.name))];
        if c.fields.is_empty() {
        } else if shape.unnamed.get(i).copied().unwrap_or(false) {
            props.push((
                "value".to_string(),
                schema_at(file, service, c.fields[0].ty, defs)?,
            ));
        } else {
            props.push((
                "fields".to_string(),
                schema_for_fields(file, service, &c.fields, defs)?,
            ));
        }
        branches.push(exact_object(props));
    }
    if branches.is_empty() {
        Some(JsonValue::Bool(false))
    } else {
        Some(JsonValue::Object(vec![(
            "oneOf".to_string(),
            JsonValue::Array(branches),
        )]))
    }
}

fn finish_schema(schema: JsonValue, defs: Defs) -> Option<JsonValue> {
    let JsonValue::Object(props) = schema else {
        return None;
    };
    let mut entries = Vec::with_capacity(props.len() + 2);
    entries.push((
        "$schema".to_string(),
        JsonValue::string("https://json-schema.org/draft/2020-12/schema"),
    ));
    entries.extend(props);
    if !defs.order.is_empty() {
        let mut ordered = Vec::with_capacity(defs.order.len());
        for name in defs.order {
            let def = defs.schemas.get(&name)?.clone();
            ordered.push((name, def));
        }
        entries.push(("$defs".to_string(), JsonValue::Object(ordered)));
    }
    Some(JsonValue::Object(entries))
}

#[must_use]
pub fn is_result_type(file: &BytecodeFile, ty: u32) -> bool {
    let def = file.types.get(ty);
    def.kind == TypeKind::Choice
        && def
            .name
            .as_deref()
            .is_some_and(|n| n.starts_with("Result("))
        && def.cases.len() == 2
        && def.cases[0].name == "Ok"
        && def.cases[1].name == "Error"
        && def.cases[0].unnamed
        && def.cases[1].unnamed
}

fn build_tool_schema(
    file: &BytecodeFile,
    service: &ServiceDef,
    tool: &ServiceTool,
) -> Option<JsonValue> {
    let mut in_defs = Defs::default();
    let mut in_props = Vec::with_capacity(tool.argument_types.len());
    for (&aname_idx, &aty) in tool.argument_names.iter().zip(&tool.argument_types) {
        let aname = file.string(aname_idx).to_string();
        in_props.push((aname, schema_at(file, service, aty, &mut in_defs)?));
    }
    let input_schema = finish_schema(exact_object(in_props), in_defs)?;

    let mut reply_ty = tool.result_type;
    let err_ty = if is_result_type(file, reply_ty) {
        let def = file.types.get(reply_ty);
        reply_ty = def.cases[0].fields[0].ty;
        Some(def.cases[1].fields[0].ty)
    } else {
        None
    };
    if !tool.read_only {
        reply_ty = *file.types.get(reply_ty).parameters.get(1)?;
    }

    let mut out_defs = Defs::default();
    let val_schema = schema_at(file, service, reply_ty, &mut out_defs)?;
    let mut branches = vec![exact_object(vec![("value".to_string(), val_schema)])];
    if let Some(ety) = err_ty {
        let fail_schema = schema_at(file, service, ety, &mut out_defs)?;
        branches.push(exact_object(vec![(
            "error".to_string(),
            exact_object(vec![
                ("kind".to_string(), const_schema("application")),
                ("value".to_string(), fail_schema),
            ]),
        )]));
    }
    branches.push(exact_object(vec![(
        "error".to_string(),
        exact_object(vec![
            ("kind".to_string(), const_schema("runtime")),
            (
                "code".to_string(),
                enum_schema(&[
                    "invalid_arguments",
                    "busy",
                    "stopped",
                    "memory_limit",
                    "work_limit",
                    "handler_failed",
                    "store_failed",
                    "rate_limited",
                    "response_limit",
                    "internal_error",
                ]),
            ),
            ("message".to_string(), typed("string")),
            (
                "effect".to_string(),
                enum_schema(&["none", "applied", "unknown"]),
            ),
        ]),
    )]));
    let output_schema = finish_schema(
        JsonValue::Object(vec![
            ("type".to_string(), JsonValue::string("object")),
            ("oneOf".to_string(), JsonValue::Array(branches)),
        ]),
        out_defs,
    )?;

    Some(JsonValue::Object(vec![
        (
            "name".to_string(),
            JsonValue::string(file.string(tool.name)),
        ),
        (
            "description".to_string(),
            JsonValue::string(file.string(tool.description)),
        ),
        ("inputSchema".to_string(), input_schema),
        ("outputSchema".to_string(), output_schema),
    ]))
}
