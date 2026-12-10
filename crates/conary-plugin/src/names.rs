//! The contract's unit enums, written as names on the wire: a kind, a
//! judge's trigger, a finding's severity, a sandbox, a judgment, a check's
//! verdict. [`named!`] takes each variant's name once and gives it to serde
//! and to `as_str`, so the wire and the borrowed name can't drift apart, and
//! naming one neither allocates nor goes through a JSON value.

/// An enum of unit variants, each `Variant = "name"`: serde writes and
/// reads the name, `as_str` borrows it, and `ALL` holds every variant in the
/// order they're declared. The enum derives serde's traits and `Copy`
/// itself.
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

            /// Its name, as the wire writes it.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    };
}

pub(crate) use named;
