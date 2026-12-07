//! Hand-written building blocks used by the generated wire model.
//!
//! The macros here encode the upstream Effect/Schema conventions once so the
//! generated modules stay declarative:
//!
//! * [`string_id!`] — branded, trimmed, non-blank string identifiers.
//! * [`string_enum!`] — string literal unions. Every enum carries an
//!   `Unknown(String)` variant so values added by a newer peer survive a
//!   decode/encode round trip instead of failing the whole payload.
//! * [`string_literal!`] — a single string literal (discriminant fields).
//! * [`tagged_union!`] — discriminated unions keyed by a literal field. Member
//!   structs keep their own tag field, so they are wire-exact on their own.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Arbitrary JSON carried through unchanged.
pub type Json = serde_json::Value;

/// Upstream `Schema.DateTimeUtc` / `IsoDateTime`: an ISO-8601 UTC timestamp string.
pub type DateTimeUtc = String;

/// Upstream `Schema.DurationFromMillis`: a duration in milliseconds.
pub type DurationMillis = f64;

/// A schema with no inhabitants (upstream `Schema.Never`), e.g. an RPC that cannot fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Never {}

impl Serialize for Never {
    fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        match *self {}
    }
}

impl<'de> Deserialize<'de> for Never {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom("value of type never"))
    }
}

/// Upstream `Schema.Void`: `null` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Void;

impl Serialize for Void {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

impl<'de> Deserialize<'de> for Void {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Only `null`: an untagged union must not match a `Void` member against real data.
        <()>::deserialize(deserializer).map(|()| Void)
    }
}

/// The JSON encoding of an Effect `Option`: `{"_tag":"None"}` or
/// `{"_tag":"Some","value":…}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum EffectOption<T> {
    #[default]
    None,
    Some {
        value: T,
    },
}

impl<T> EffectOption<T> {
    pub fn into_option(self) -> Option<T> {
        self.into()
    }

    pub fn as_option(&self) -> Option<&T> {
        match self {
            Self::None => None,
            Self::Some { value } => Some(value),
        }
    }
}

impl<T> From<Option<T>> for EffectOption<T> {
    fn from(value: Option<T>) -> Self {
        match value {
            None => Self::None,
            Some(value) => Self::Some { value },
        }
    }
}

impl<T> From<EffectOption<T>> for Option<T> {
    fn from(value: EffectOption<T>) -> Self {
        match value {
            EffectOption::None => None,
            EffectOption::Some { value } => Some(value),
        }
    }
}

/// `optionalKey(NullOr(T))`: distinguishes an absent key (`None`) from an
/// explicit `null` (`Some(None)`), which patches use to clear a value.
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }

    pub fn serialize<T, S>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        match value {
            Some(Some(value)) => serializer.serialize_some(value),
            _ => serializer.serialize_none(),
        }
    }
}

/// Upstream `ForwardCompatibleOptional` / `ForwardCompatibleNullable` /
/// `OmittedWhenNull`: a value this build cannot read decodes to `None`
/// instead of failing the surrounding payload.
pub fn lenient_option<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    let raw = Json::deserialize(deserializer)?;
    Ok(serde_json::from_value(raw).ok())
}

/// Upstream `ForwardCompatibleArray`: elements this build cannot read are dropped.
pub fn lenient_vec<'de, T, D>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    let raw = Vec::<Json>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

/// [`lenient_vec`] for an optional key.
pub fn lenient_option_vec<'de, T, D>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    let raw = Option::<Vec<Json>>::deserialize(deserializer)?;
    Ok(raw.map(|values| {
        values
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect()
    }))
}

/// Why a string identifier was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{type_name} must be a non-blank string")]
pub struct BlankIdError {
    pub type_name: &'static str,
}

/// Declares a branded string identifier (upstream `makeEntityId`).
///
/// Decoding trims the value and rejects blank strings, as upstream does.
#[doc(hidden)]
#[macro_export]
macro_rules! __string_id_common {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Wraps a value without validating it.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl ::std::convert::AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl ::std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl ::std::convert::From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl ::std::convert::From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl ::std::convert::From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }
    };
}

/// Declares a trimmed, non-blank string identifier newtype.
#[macro_export]
macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $crate::__string_id_common!($(#[$meta])* $name);

        impl $name {
            /// Trims the value and rejects blank strings.
            pub fn parse(value: &str) -> Result<Self, $crate::support::BlankIdError> {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    Err($crate::support::BlankIdError { type_name: stringify!($name) })
                } else {
                    Ok(Self(trimmed.to_owned()))
                }
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::support::BlankIdError;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <String as ::serde::Deserialize>::deserialize(deserializer)?;
                Self::parse(&raw).map_err(::serde::de::Error::custom)
            }
        }
    };
}

/// Declares a string identifier newtype that accepts any string verbatim.
#[macro_export]
macro_rules! opaque_string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $crate::__string_id_common!($(#[$meta])* $name);

        impl ::std::str::FromStr for $name {
            type Err = ::std::convert::Infallible;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self(value.to_owned()))
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                <String as ::serde::Deserialize>::deserialize(deserializer).map(Self)
            }
        }
    };
}

#[macro_export]
macro_rules! scalar_id {
    ($(#[$meta:meta])* $name:ident, $inner:ty) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, PartialOrd, ::serde::Serialize, ::serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub $inner);

        impl ::std::convert::From<$inner> for $name {
            fn from(value: $inner) -> Self {
                Self(value)
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                ::std::fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

/// Declares a string literal union with a forward-compatible `Unknown` variant.
#[macro_export]
macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($variant,)+
            /// A value this build does not know about.
            Unknown(String),
        }

        impl $name {
            /// Every value known to this build, in upstream declaration order.
            pub const KNOWN: &'static [&'static str] = &[$($value),+];

            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)+
                    Self::Unknown(value) => value,
                }
            }

            pub fn is_known(&self) -> bool {
                !matches!(self, Self::Unknown(_))
            }
        }

        impl ::std::convert::From<&str> for $name {
            fn from(value: &str) -> Self {
                match value {
                    $($value => Self::$variant,)+
                    other => Self::Unknown(other.to_owned()),
                }
            }
        }

        impl ::std::convert::From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $($value => Self::$variant,)+
                    _ => Self::Unknown(value),
                }
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = ::std::convert::Infallible;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self::from(value))
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <::std::borrow::Cow<'de, str> as ::serde::Deserialize>::deserialize(deserializer)?;
                Ok(match raw {
                    ::std::borrow::Cow::Borrowed(value) => Self::from(value),
                    ::std::borrow::Cow::Owned(value) => Self::from(value),
                })
            }
        }
    };
}

/// Declares a single string literal. Decoding any other value fails, which is
/// what lets it act as a discriminant.
#[macro_export]
macro_rules! string_literal {
    ($(#[$meta:meta])* $name:ident = $value:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name;

        impl $name {
            pub const VALUE: &'static str = $value;
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str($value)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <::std::borrow::Cow<'de, str> as ::serde::Deserialize>::deserialize(deserializer)?;
                if raw == $value {
                    Ok(Self)
                } else {
                    Err(::serde::de::Error::invalid_value(
                        ::serde::de::Unexpected::Str(&raw),
                        &concat!("the literal \"", $value, "\""),
                    ))
                }
            }
        }
    };
}

/// A union member whose discriminant this build does not know (upstream
/// `UnknownUnionMember`). The raw JSON is kept so it can be stored and
/// forwarded; upstream drops it and refuses to encode it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownMember {
    pub tag: String,
    pub raw: Json,
}

/// Reads the string discriminant of a tagged union member.
pub fn read_tag<'a, E: serde::de::Error>(
    value: &'a Json,
    field: &'static str,
    union_name: &'static str,
) -> Result<&'a str, E> {
    value.get(field).and_then(Json::as_str).ok_or_else(|| {
        E::custom(format_args!(
            "{union_name}: missing string discriminant `{field}`"
        ))
    })
}

/// Declares a discriminated union.
///
/// `closed` unions reject unknown discriminants. `open` unions (upstream
/// `ForwardCompatibleUnion`) decode them to `Unknown`; a *known* discriminant
/// must still decode in full.
#[macro_export]
macro_rules! tagged_union {
    (@impl $(#[$meta:meta])* $name:ident, $tag:literal, { $($variant:ident($ty:ty) = [$($value:literal),+]),+ $(,)? }, [$($unknown:tt)*], $on_unknown:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq)]
        #[allow(clippy::large_enum_variant)]
        pub enum $name {
            $($variant($ty),)+
            $($unknown)*
        }

        impl $name {
            /// The JSON field that discriminates the members.
            pub const TAG_FIELD: &'static str = $tag;
            /// Every discriminant known to this build.
            pub const KNOWN_TAGS: &'static [&'static str] = &[$($($value),+),+];
        }

        $(
            impl ::std::convert::From<$ty> for $name {
                fn from(value: $ty) -> Self {
                    Self::$variant(value)
                }
            }
        )+

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <$crate::support::Json as ::serde::Deserialize>::deserialize(deserializer)?;
                let tag = $crate::support::read_tag::<D::Error>(&raw, $tag, stringify!($name))?.to_owned();
                match tag.as_str() {
                    $($($value)|+ => ::serde_json::from_value::<$ty>(raw)
                        .map(Self::$variant)
                        .map_err(|error| <D::Error as ::serde::de::Error>::custom(format_args!(
                            "{} `{}`: {}", stringify!($name), tag, error
                        ))),)+
                    _ => {
                        let on_unknown: fn(String, $crate::support::Json) -> Result<Self, String> = $on_unknown;
                        on_unknown(tag, raw).map_err(<D::Error as ::serde::de::Error>::custom)
                    }
                }
            }
        }
    };
    ($(#[$meta:meta])* closed $name:ident, $tag:literal, { $($body:tt)+ }) => {
        $crate::tagged_union!(@impl $(#[$meta])* $name, $tag, { $($body)+ }, [],
            |tag, _raw| Err(format!("{}: unknown `{}` value `{}`", stringify!($name), $tag, tag)));

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                $crate::tagged_union!(@serialize self, serializer, { $($body)+ })
            }
        }
    };
    ($(#[$meta:meta])* open $name:ident, $tag:literal, { $($body:tt)+ }) => {
        $crate::tagged_union!(@impl $(#[$meta])* $name, $tag, { $($body)+ },
            [
                /// A member this build does not know about.
                Unknown($crate::support::UnknownMember),
            ],
            |tag, raw| Ok(Self::Unknown($crate::support::UnknownMember { tag, raw })));

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if let Self::Unknown(member) = self {
                    return ::serde::Serialize::serialize(&member.raw, serializer);
                }
                $crate::tagged_union!(@serialize self, serializer, { $($body)+ })
            }
        }
    };
    (@serialize $self:ident, $serializer:ident, { $($variant:ident($ty:ty) = [$($value:literal),+]),+ $(,)? }) => {
        #[allow(unreachable_patterns)]
        match $self {
            $(Self::$variant(value) => ::serde::Serialize::serialize(value, $serializer),)+
            _ => unreachable!("unknown members are serialized before this match"),
        }
    };
}
