//! Recorded settlement status grants on a head commit, keeping each grant's
//! GitHub status context so configuration changes still revoke prior grants.

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

/// A recorded landing/train permission grant for `(head, context)`.
///
/// Older persisted records store bare head strings in `live` and `cleanup`,
/// which deserialize with [`super::super::SETTLED`] (`"review-settled"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Grant {
    pub head: String,
    pub context: String,
}

impl Grant {
    /// Creates a grant for `head` under status `context`.
    pub fn new(head: impl Into<String>, context: impl Into<String>) -> Self {
        Self {
            head: head.into(),
            context: context.into(),
        }
    }
}

fn default_settled() -> String {
    super::super::SETTLED.to_owned()
}

impl<'de> Deserialize<'de> for Grant {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full {
            head: String,
            #[serde(default = "default_settled")]
            context: String,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Head(String),
            Full(Full),
        }

        match Input::deserialize(deserializer)? {
            Input::Head(head) => Ok(Self {
                head,
                context: default_settled(),
            }),
            Input::Full(Full { head, context }) => {
                if context.is_empty() {
                    return Err(D::Error::custom("grant context must not be empty"));
                }
                Ok(Self { head, context })
            }
        }
    }
}
