//! PHP values that can cross thread boundaries: scalars and arrays.
//!
//! Used for extension worker messages and the return values of worker
//! handlers. Conversion to and from `zval` happens on the PHP thread that
//! owns the zval (see `callbacks`).

/// Key of a PHP array entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ArrayKey {
    Int(i64),
    String(Vec<u8>),
}

impl From<&str> for ArrayKey {
    fn from(value: &str) -> Self {
        Self::String(value.as_bytes().to_vec())
    }
}

impl From<i64> for ArrayKey {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

/// A PHP value without objects or resources.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum PhpValue {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Vec<u8>),
    /// An ordered array; packed lists use consecutive integer keys from 0.
    Array(Vec<(ArrayKey, PhpValue)>),
}

impl PhpValue {
    /// Builds a packed list.
    pub fn list(values: impl IntoIterator<Item = PhpValue>) -> Self {
        Self::Array(
            values
                .into_iter()
                .enumerate()
                .map(|(i, v)| (ArrayKey::Int(i as i64), v))
                .collect(),
        )
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => std::str::from_utf8(s).ok(),
            _ => None,
        }
    }

    /// Looks up a key of an array value.
    pub fn get(&self, key: &str) -> Option<&PhpValue> {
        match self {
            Self::Array(entries) => entries
                .iter()
                .find(|(k, _)| matches!(k, ArrayKey::String(s) if s == key.as_bytes()))
                .map(|(_, v)| v),
            _ => None,
        }
    }
}

impl From<&str> for PhpValue {
    fn from(value: &str) -> Self {
        Self::String(value.as_bytes().to_vec())
    }
}

impl From<String> for PhpValue {
    fn from(value: String) -> Self {
        Self::String(value.into_bytes())
    }
}

impl From<i64> for PhpValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<bool> for PhpValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for PhpValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}
