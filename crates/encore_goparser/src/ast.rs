//! Lightweight `serde_json::Value`-backed views over the Go AST JSON.
//!
//! The parser's canonical output is the typed [`crate::goast`] tree; its JSON
//! serialization (byte-compatible with Go's `go/ast` reflection encoding) is what
//! the Go-oracle golden tests compare. [`File`] and [`Package`] name the JSON
//! shapes they pass around; navigating the AST itself is done on the typed tree
//! (see [`crate::visit`]), not here.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct File {
    pub raw: Value,
}

impl File {
    pub fn new(raw: Value) -> Self {
        Self { raw }
    }

    /// The package name, read from the file's `Name` identifier.
    pub fn name(&self) -> Option<&str> {
        self.raw
            .get("Name")
            .and_then(|name| name.get("Name"))
            .and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    pub name: String,
    pub files: BTreeMap<String, File>,
}
