use std::borrow::Borrow;
use std::fmt::Display;
use std::hash::Hash;
use std::ops::Deref;

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
pub struct EncoreName(String);

impl Deref for EncoreName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for EncoreName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for EncoreName {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for EncoreName {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<&String> for EncoreName {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}

impl Borrow<str> for EncoreName {
    fn borrow(&self) -> &str {
        &self.0
    }
}
impl Borrow<str> for &EncoreName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Borrow<String> for EncoreName {
    fn borrow(&self) -> &String {
        &self.0
    }
}

impl Borrow<String> for &EncoreName {
    fn borrow(&self) -> &String {
        &self.0
    }
}

impl Display for EncoreName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<EncoreName> for String {
    fn from(value: EncoreName) -> Self {
        value.0
    }
}

impl From<&EncoreName> for String {
    fn from(value: &EncoreName) -> Self {
        value.0.clone()
    }
}

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
pub struct CloudName(String);

impl Borrow<String> for &CloudName {
    fn borrow(&self) -> &String {
        &self.0
    }
}

impl Borrow<String> for CloudName {
    fn borrow(&self) -> &String {
        &self.0
    }
}

impl AsRef<str> for CloudName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Deref for CloudName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Display for CloudName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for CloudName {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<CloudName> for String {
    fn from(val: CloudName) -> Self {
        val.0
    }
}

impl From<&CloudName> for String {
    fn from(value: &CloudName) -> Self {
        value.0.clone()
    }
}
