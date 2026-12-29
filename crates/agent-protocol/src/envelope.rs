use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ErrorBody;
use crate::types::API_VERSION;
use crate::util::new_id;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub api_version: String,
    pub request_id: String,
}

impl Default for Meta {
    fn default() -> Self {
        Self { api_version: API_VERSION.to_string(), request_id: new_id("r") }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Envelope {
    pub ok: bool,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    pub meta: Meta,
}

impl Envelope {
    pub fn ok(data: Value) -> Self {
        Self { ok: true, data, error: None, meta: Meta::default() }
    }
    pub fn err(error: ErrorBody) -> Self {
        Self { ok: false, data: Value::Null, error: Some(error), meta: Meta::default() }
    }
    pub fn with_request_id(mut self, id: &str) -> Self {
        self.meta.request_id = id.to_string();
        self
    }
}

impl From<Result<Value, ErrorBody>> for Envelope {
    fn from(r: Result<Value, ErrorBody>) -> Self {
        match r {
            Ok(v) => Envelope::ok(v),
            Err(e) => Envelope::err(e),
        }
    }
}
