use std::collections::BTreeMap;
use thiserror::Error;

/// Errors returned while parsing a `.proto` (proto3) definition.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtoParseError {
    #[error("unexpected end of input while {context}")]
    UnexpectedEof { context: &'static str },
    #[error("expected '{expected}', found '{found}' at token index {pos}")]
    ExpectedToken {
        expected: &'static str,
        found: String,
        pos: usize,
    },
    #[error("invalid field number '{raw}' at token index {pos}")]
    InvalidFieldNumber { raw: String, pos: usize },
    #[error("invalid enum value '{raw}' at token index {pos}")]
    InvalidEnumValue { raw: String, pos: usize },
    #[error("unsupported or malformed declaration '{token}' at token index {pos}")]
    UnexpectedToken { token: String, pos: usize },
}

/// Cardinality label for a `.proto` message field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldLabel {
    Singular,
    Optional,
    Repeated,
}

/// Field type inside a `.proto` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoFieldType {
    Double,
    Float,
    Int32,
    Int64,
    Uint32,
    Uint64,
    Sint32,
    Sint64,
    Fixed32,
    Fixed64,
    Sfixed32,
    Sfixed64,
    Bool,
    String,
    Bytes,
    Map {
        key: Box<ProtoFieldType>,
        value: Box<ProtoFieldType>,
    },
    /// Reference to a message or enum type (qualified or unqualified).
    Named(String),
}

impl ProtoFieldType {
    #[must_use]
    pub fn from_type_name(name: &str) -> Self {
        match name {
            "double" => Self::Double,
            "float" => Self::Float,
            "int32" => Self::Int32,
            "int64" => Self::Int64,
            "uint32" => Self::Uint32,
            "uint64" => Self::Uint64,
            "sint32" => Self::Sint32,
            "sint64" => Self::Sint64,
            "fixed32" => Self::Fixed32,
            "fixed64" => Self::Fixed64,
            "sfixed32" => Self::Sfixed32,
            "sfixed64" => Self::Sfixed64,
            "bool" => Self::Bool,
            "string" => Self::String,
            "bytes" => Self::Bytes,
            other => Self::Named(other.to_string()),
        }
    }
}

/// A single field within a `.proto` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoField {
    pub name: String,
    pub number: u32,
    pub field_type: ProtoFieldType,
    pub label: FieldLabel,
    pub oneof_group: Option<String>,
    pub doc: Option<String>,
}

/// A `.proto` enum definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoEnum {
    pub name: String,
    pub values: Vec<(String, i32)>,
    pub doc: Option<String>,
}

/// A `.proto` message definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoMessage {
    pub name: String,
    pub fields: Vec<ProtoField>,
    pub nested_messages: Vec<ProtoMessage>,
    pub nested_enums: Vec<ProtoEnum>,
    pub doc: Option<String>,
}

/// A single RPC method inside a `.proto` service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoMethod {
    pub name: String,
    pub input_type: String,
    pub output_type: String,
    pub client_streaming: bool,
    pub server_streaming: bool,
    pub doc: Option<String>,
}

/// A `.proto` service definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoService {
    pub name: String,
    pub methods: Vec<ProtoMethod>,
    pub doc: Option<String>,
}

/// Parsed representation of a single `.proto` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoFile {
    pub package: Option<String>,
    pub services: Vec<ProtoService>,
    pub messages: Vec<ProtoMessage>,
    pub enums: Vec<ProtoEnum>,
}

/// Indexed RPC descriptor stored inside [`ProtoRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredRpc {
    /// Canonical gRPC path, e.g. `"/payments.PaymentService/Charge"`.
    pub grpc_path: String,
    pub package: Option<String>,
    pub service_name: String,
    pub method: ProtoMethod,
    /// Qualified input message name resolved against the file's package.
    pub input_type_qualified: String,
    /// Qualified output message name resolved against the file's package.
    pub output_type_qualified: String,
}

/// Registry of parsed `.proto` definitions for runtime wire decoding and MCP projection.
#[derive(Debug, Clone, Default)]
pub struct ProtoRegistry {
    rpcs: BTreeMap<String, RegisteredRpc>,
    messages: BTreeMap<String, ProtoMessage>,
    enums: BTreeMap<String, ProtoEnum>,
}

impl ProtoRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses a `.proto` source string and registers all its services, messages, and enums.
    pub fn register_proto_str(&mut self, source: &str) -> Result<ProtoFile, ProtoParseError> {
        let file = parse_proto(source)?;
        self.register_file(&file);
        Ok(file)
    }

    /// Registers a previously parsed [`ProtoFile`].
    pub fn register_file(&mut self, file: &ProtoFile) {
        let pkg = file.package.as_deref().unwrap_or("");
        for msg in &file.messages {
            self.register_message_recursive(pkg, msg);
        }
        for en in &file.enums {
            let full = qualify_name(pkg, &en.name);
            self.enums.insert(full, en.clone());
            self.enums
                .entry(en.name.clone())
                .or_insert_with(|| en.clone());
        }
        for svc in &file.services {
            let qualified_svc = qualify_name(pkg, &svc.name);
            for method in &svc.methods {
                let grpc_path = format!("/{qualified_svc}/{}", method.name);
                let input_type_qualified = resolve_type_ref(pkg, &method.input_type);
                let output_type_qualified = resolve_type_ref(pkg, &method.output_type);
                self.rpcs.insert(
                    grpc_path.clone(),
                    RegisteredRpc {
                        grpc_path,
                        package: file.package.clone(),
                        service_name: svc.name.clone(),
                        method: method.clone(),
                        input_type_qualified,
                        output_type_qualified,
                    },
                );
            }
        }
    }

    fn register_message_recursive(&mut self, scope: &str, msg: &ProtoMessage) {
        let full = qualify_name(scope, &msg.name);
        self.messages.insert(full.clone(), msg.clone());
        self.messages
            .entry(msg.name.clone())
            .or_insert_with(|| msg.clone());
        for nested in &msg.nested_messages {
            self.register_message_recursive(&full, nested);
        }
        for nested_enum in &msg.nested_enums {
            let enum_full = qualify_name(&full, &nested_enum.name);
            self.enums.insert(enum_full, nested_enum.clone());
            self.enums
                .entry(nested_enum.name.clone())
                .or_insert_with(|| nested_enum.clone());
        }
    }

    pub fn get_rpc(&self, grpc_path: &str) -> Option<&RegisteredRpc> {
        self.rpcs.get(grpc_path)
    }

    pub fn rpcs(&self) -> impl Iterator<Item = &RegisteredRpc> {
        self.rpcs.values()
    }

    pub fn get_message(&self, name: &str) -> Option<&ProtoMessage> {
        let trimmed = name.trim_start_matches('.');
        self.messages.get(trimmed).or_else(|| {
            trimmed
                .rsplit('.')
                .next()
                .and_then(|short| self.messages.get(short))
        })
    }

    pub fn get_enum(&self, name: &str) -> Option<&ProtoEnum> {
        let trimmed = name.trim_start_matches('.');
        self.enums.get(trimmed).or_else(|| {
            trimmed
                .rsplit('.')
                .next()
                .and_then(|short| self.enums.get(short))
        })
    }
}

fn qualify_name(scope: &str, name: &str) -> String {
    if scope.is_empty() {
        name.to_string()
    } else {
        format!("{scope}.{name}")
    }
}

fn resolve_type_ref(pkg: &str, type_ref: &str) -> String {
    if let Some(stripped) = type_ref.strip_prefix('.') {
        stripped.to_string()
    } else if type_ref.contains('.') || pkg.is_empty() {
        type_ref.to_string()
    } else {
        format!("{pkg}.{type_ref}")
    }
}

#[derive(Debug, Clone)]
struct Token {
    text: String,
    doc_before: Option<String>,
}

fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();
    let mut pending_doc: Vec<String> = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            let comment = source[start..i].trim();
            if !comment.is_empty() {
                pending_doc.push(comment.to_string());
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Quoted string literal
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < len {
                i += 1;
            }
            let doc_before = take_doc(&mut pending_doc);
            tokens.push(Token {
                text: source[start..i].to_string(),
                doc_before,
            });
            continue;
        }
        // Single-char punctuation
        if matches!(
            b,
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b';' | b'=' | b','
        ) {
            let doc_before = take_doc(&mut pending_doc);
            tokens.push(Token {
                text: (b as char).to_string(),
                doc_before,
            });
            i += 1;
            continue;
        }
        // Identifier / qualified name / number
        let start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b'{' | b'}'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'<'
                    | b'>'
                    | b';'
                    | b'='
                    | b','
                    | b'"'
                    | b'\''
            )
            && !(bytes[i] == b'/' && i + 1 < len && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*'))
        {
            i += 1;
        }
        let doc_before = take_doc(&mut pending_doc);
        tokens.push(Token {
            text: source[start..i].to_string(),
            doc_before,
        });
    }

    tokens
}

fn take_doc(pending: &mut Vec<String>) -> Option<String> {
    if pending.is_empty() {
        None
    } else {
        let joined = pending.join(" ");
        pending.clear();
        Some(joined)
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next_token(&mut self, context: &'static str) -> Result<Token, ProtoParseError> {
        if self.pos >= self.tokens.len() {
            return Err(ProtoParseError::UnexpectedEof { context });
        }
        let tok = self.tokens[self.pos].clone();
        self.pos += 1;
        Ok(tok)
    }

    fn expect(&mut self, expected: &'static str) -> Result<Token, ProtoParseError> {
        let pos = self.pos;
        let tok = self.next_token(expected)?;
        if tok.text != expected {
            return Err(ProtoParseError::ExpectedToken {
                expected,
                found: tok.text,
                pos,
            });
        }
        Ok(tok)
    }

    fn skip_until_semicolon(&mut self) -> Result<(), ProtoParseError> {
        let mut brace_depth: usize = 0;
        loop {
            let tok = self.next_token("statement")?;
            match tok.text.as_str() {
                "{" => brace_depth += 1,
                "}" => {
                    brace_depth = brace_depth.saturating_sub(1);
                }
                ";" if brace_depth == 0 => return Ok(()),
                _ => {}
            }
        }
    }

    fn skip_bracket_options(&mut self) -> Result<(), ProtoParseError> {
        if self.peek().is_some_and(|t| t.text == "[") {
            let _ = self.next_token("[")?;
            let mut depth: usize = 1;
            while depth > 0 {
                let tok = self.next_token("field options")?;
                match tok.text.as_str() {
                    "[" => depth += 1,
                    "]" => depth -= 1,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn skip_block(&mut self) -> Result<(), ProtoParseError> {
        self.expect("{")?;
        let mut depth: usize = 1;
        while depth > 0 {
            let tok = self.next_token("block")?;
            match tok.text.as_str() {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_file(&mut self) -> Result<ProtoFile, ProtoParseError> {
        let mut package = None;
        let mut services = Vec::new();
        let mut messages = Vec::new();
        let mut enums = Vec::new();

        while let Some(tok) = self.peek().cloned() {
            match tok.text.as_str() {
                "syntax" | "edition" | "import" | "option" => {
                    self.skip_until_semicolon()?;
                }
                "package" => {
                    let _ = self.next_token("package")?;
                    let pkg_name = self.next_token("package name")?;
                    self.expect(";")?;
                    package = Some(pkg_name.text);
                }
                "service" => {
                    services.push(self.parse_service()?);
                }
                "message" => {
                    messages.push(self.parse_message()?);
                }
                "enum" => {
                    enums.push(self.parse_enum()?);
                }
                ";" => {
                    let _ = self.next_token(";")?;
                }
                other => {
                    return Err(ProtoParseError::UnexpectedToken {
                        token: other.to_string(),
                        pos: self.pos,
                    });
                }
            }
        }

        Ok(ProtoFile {
            package,
            services,
            messages,
            enums,
        })
    }

    fn parse_service(&mut self) -> Result<ProtoService, ProtoParseError> {
        let kw = self.expect("service")?;
        let name = self.next_token("service name")?.text;
        self.expect("{")?;

        let mut methods = Vec::new();
        while let Some(tok) = self.peek().cloned() {
            match tok.text.as_str() {
                "}" => {
                    let _ = self.next_token("}")?;
                    break;
                }
                "rpc" => {
                    methods.push(self.parse_rpc()?);
                }
                "option" => {
                    self.skip_until_semicolon()?;
                }
                ";" => {
                    let _ = self.next_token(";")?;
                }
                other => {
                    return Err(ProtoParseError::UnexpectedToken {
                        token: other.to_string(),
                        pos: self.pos,
                    });
                }
            }
        }

        Ok(ProtoService {
            name,
            methods,
            doc: kw.doc_before,
        })
    }

    fn parse_rpc(&mut self) -> Result<ProtoMethod, ProtoParseError> {
        let kw = self.expect("rpc")?;
        let name = self.next_token("rpc name")?.text;
        self.expect("(")?;
        let (client_streaming, input_type) = self.parse_rpc_type()?;
        self.expect(")")?;
        self.expect("returns")?;
        self.expect("(")?;
        let (server_streaming, output_type) = self.parse_rpc_type()?;
        self.expect(")")?;

        if self.peek().is_some_and(|t| t.text == "{") {
            self.skip_block()?;
        } else {
            self.expect(";")?;
        }

        Ok(ProtoMethod {
            name,
            input_type,
            output_type,
            client_streaming,
            server_streaming,
            doc: kw.doc_before,
        })
    }

    fn parse_rpc_type(&mut self) -> Result<(bool, String), ProtoParseError> {
        let first = self.next_token("rpc type")?;
        if first.text == "stream" {
            let ty = self.next_token("stream rpc type")?.text;
            Ok((true, ty))
        } else {
            Ok((false, first.text))
        }
    }

    fn parse_message(&mut self) -> Result<ProtoMessage, ProtoParseError> {
        let kw = self.expect("message")?;
        let name = self.next_token("message name")?.text;
        self.expect("{")?;

        let mut fields = Vec::new();
        let mut nested_messages = Vec::new();
        let mut nested_enums = Vec::new();

        while let Some(tok) = self.peek().cloned() {
            match tok.text.as_str() {
                "}" => {
                    let _ = self.next_token("}")?;
                    break;
                }
                "message" => {
                    nested_messages.push(self.parse_message()?);
                }
                "enum" => {
                    nested_enums.push(self.parse_enum()?);
                }
                "option" | "reserved" | "extensions" => {
                    self.skip_until_semicolon()?;
                }
                "oneof" => {
                    self.parse_oneof(&mut fields)?;
                }
                ";" => {
                    let _ = self.next_token(";")?;
                }
                _ => {
                    fields.push(self.parse_field(None)?);
                }
            }
        }

        Ok(ProtoMessage {
            name,
            fields,
            nested_messages,
            nested_enums,
            doc: kw.doc_before,
        })
    }

    fn parse_oneof(&mut self, fields: &mut Vec<ProtoField>) -> Result<(), ProtoParseError> {
        let _ = self.expect("oneof")?;
        let group_name = self.next_token("oneof name")?.text;
        self.expect("{")?;
        while let Some(tok) = self.peek().cloned() {
            match tok.text.as_str() {
                "}" => {
                    let _ = self.next_token("}")?;
                    break;
                }
                "option" => {
                    self.skip_until_semicolon()?;
                }
                ";" => {
                    let _ = self.next_token(";")?;
                }
                _ => {
                    fields.push(self.parse_field(Some(group_name.clone()))?);
                }
            }
        }
        Ok(())
    }

    fn parse_field(&mut self, oneof_group: Option<String>) -> Result<ProtoField, ProtoParseError> {
        let mut first = self.next_token("field label or type")?;
        let doc = first.doc_before.take();
        let (label, type_tok) = match first.text.as_str() {
            "repeated" => (FieldLabel::Repeated, self.next_token("field type")?),
            "optional" => (FieldLabel::Optional, self.next_token("field type")?),
            "required" => (FieldLabel::Singular, self.next_token("field type")?),
            _ => (FieldLabel::Singular, first),
        };

        let field_type = if type_tok.text == "map" {
            self.expect("<")?;
            let key_ty = ProtoFieldType::from_type_name(&self.next_token("map key type")?.text);
            self.expect(",")?;
            let val_ty = ProtoFieldType::from_type_name(&self.next_token("map value type")?.text);
            self.expect(">")?;
            ProtoFieldType::Map {
                key: Box::new(key_ty),
                value: Box::new(val_ty),
            }
        } else {
            ProtoFieldType::from_type_name(&type_tok.text)
        };

        let name = self.next_token("field name")?.text;
        self.expect("=")?;
        let num_pos = self.pos;
        let num_tok = self.next_token("field number")?;
        let number =
            num_tok
                .text
                .parse::<u32>()
                .map_err(|_| ProtoParseError::InvalidFieldNumber {
                    raw: num_tok.text,
                    pos: num_pos,
                })?;
        self.skip_bracket_options()?;
        self.expect(";")?;

        Ok(ProtoField {
            name,
            number,
            field_type,
            label,
            oneof_group,
            doc,
        })
    }

    fn parse_enum(&mut self) -> Result<ProtoEnum, ProtoParseError> {
        let kw = self.expect("enum")?;
        let name = self.next_token("enum name")?.text;
        self.expect("{")?;

        let mut values = Vec::new();
        while let Some(tok) = self.peek().cloned() {
            match tok.text.as_str() {
                "}" => {
                    let _ = self.next_token("}")?;
                    break;
                }
                "option" | "reserved" => {
                    self.skip_until_semicolon()?;
                }
                ";" => {
                    let _ = self.next_token(";")?;
                }
                _ => {
                    let val_name = self.next_token("enum value name")?.text;
                    self.expect("=")?;
                    let val_pos = self.pos;
                    let val_num_tok = self.next_token("enum value number")?;
                    let val_num = val_num_tok.text.parse::<i32>().map_err(|_| {
                        ProtoParseError::InvalidEnumValue {
                            raw: val_num_tok.text,
                            pos: val_pos,
                        }
                    })?;
                    self.skip_bracket_options()?;
                    self.expect(";")?;
                    values.push((val_name, val_num));
                }
            }
        }

        Ok(ProtoEnum {
            name,
            values,
            doc: kw.doc_before,
        })
    }
}

/// Parses a proto3 text definition into a [`ProtoFile`] without requiring `protoc`.
pub fn parse_proto(source: &str) -> Result<ProtoFile, ProtoParseError> {
    let tokens = tokenize(source);
    let mut parser = Parser::new(tokens);
    parser.parse_file()
}
