use std::fmt;
use std::marker::PhantomData;

pub trait NamedEnum: Copy + fmt::Debug + 'static {
    const ALL: &[Self];
    const KIND: &str;

    fn as_str(self) -> &'static str;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseNamedEnumError<T: NamedEnum> {
    pub value: String,
    _marker: PhantomData<T>,
}

impl<T: NamedEnum> ParseNamedEnumError<T> {
    pub fn new(value: String) -> Self {
        Self {
            value,
            _marker: PhantomData,
        }
    }
}

impl<T: NamedEnum> fmt::Display for ParseNamedEnumError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let allowed: Vec<&str> = T::ALL.iter().map(|v| v.as_str()).collect();
        write!(
            f,
            "invalid {} '{}': expected one of {}",
            T::KIND,
            self.value,
            allowed.join(", ")
        )
    }
}

impl<T: NamedEnum> std::error::Error for ParseNamedEnumError<T> {}

pub fn parse_named_enum<T: NamedEnum>(s: &str) -> Result<T, ParseNamedEnumError<T>> {
    T::ALL
        .iter()
        .copied()
        .find(|v| v.as_str() == s)
        .ok_or_else(|| ParseNamedEnumError::new(s.to_owned()))
}
