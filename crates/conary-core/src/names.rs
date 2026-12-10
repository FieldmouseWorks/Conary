//! Enums written as names: a check's kind, an outcome, a class, a change's
//! status. The log writes them through serde and the ledger index stores
//! and reads them back as text, so [`named!`] takes each variant's name
//! once and gives it to all three, serde, [`as_str`](Status::as_str) and
//! [`FromStr`](std::str::FromStr): they can't drift apart, and neither
//! direction copies or goes through a JSON value.

use std::fmt;

/// Text that isn't the name of any of an enum's variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownName {
    /// The enum's own name.
    pub what: &'static str,
    pub name: String,
}

impl fmt::Display for UnknownName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} isn't a {}", self.name, self.what)
    }
}

impl std::error::Error for UnknownName {}

/// An enum of unit variants, each `Variant = "name"`: serde writes and
/// reads the name, `as_str` borrows it, `FromStr` takes it back, and `ALL`
/// holds every variant in the order they're declared. The enum derives
/// serde's traits and `Copy` itself.
macro_rules! named {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident = $text:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                #[serde(rename = $text)]
                $variant,
            )+
        }

        impl $name {
            /// Every one, in the order they're declared.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// Its name, as the log writes it.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = $crate::names::UnknownName;

            /// The variant `text` names, as [`Self::as_str`] gives it.
            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    _ => Err($crate::names::UnknownName {
                        what: stringify!($name),
                        name: text.to_owned(),
                    }),
                }
            }
        }
    };
}

pub(crate) use named;

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use crate::ledger::Status;
    use crate::op::{CheckKind, Outcome};
    use crate::policy::Class;

    fn agree<T>(all: &[T])
    where
        T: Copy + std::fmt::Debug + PartialEq + Serialize + DeserializeOwned,
        T: std::str::FromStr<Err = super::UnknownName>,
        T: Named,
    {
        let mut names = Vec::new();
        for &v in all {
            let name = v.name();
            assert_eq!(serde_json::to_value(v).unwrap(), name, "{v:?}");
            assert_eq!(serde_json::from_value::<T>(name.into()).unwrap(), v);
            assert_eq!(name.parse::<T>(), Ok(v));
            names.push(name);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), all.len(), "two variants share a name");
        let unknown = "no such name".parse::<T>().unwrap_err();
        assert_eq!(unknown.name, "no such name");
    }

    /// `as_str` through a trait, so one test takes every enum.
    trait Named {
        fn name(self) -> &'static str;
    }

    macro_rules! names {
        ($($t:ty),*) => {$(
            impl Named for $t {
                fn name(self) -> &'static str {
                    self.as_str()
                }
            }
        )*};
    }
    names!(CheckKind, Outcome, Class, Status);

    #[test]
    fn every_name_is_the_one_serde_writes_and_reads_back() {
        agree(CheckKind::ALL);
        agree(Outcome::ALL);
        agree(Class::ALL);
        agree(Status::ALL);
        // The names the log and the index already hold.
        assert_eq!(
            CheckKind::ALL
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>(),
            ["ci", "review", "proof", "judge", "negative"]
        );
        assert_eq!(
            Outcome::ALL.iter().map(|o| o.as_str()).collect::<Vec<_>>(),
            ["pass", "fail", "error", "none"]
        );
        assert_eq!(
            Class::ALL.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            ["R0", "R1", "R2"]
        );
        assert_eq!(
            Status::ALL.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            ["open", "closed", "landed", "reverted"]
        );
    }
}
