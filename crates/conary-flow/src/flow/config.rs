//! The flow's configuration file and plugin executables.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::persist::Result;
use super::{Evidence, Settings};

/// The executables the flow starts its work with. An omitted one leaves its
/// step waiting.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Plugins {
    /// The fix plugin's executable.
    #[schemars(extend("x-spender" = true))]
    pub fix: Option<PathBuf>,
    /// The judge plugin's executable.
    #[schemars(extend("x-spender" = true))]
    pub judge: Option<PathBuf>,
    /// The proof plugin's executable.
    #[schemars(extend("x-spender" = true))]
    pub proof: Option<PathBuf>,
    /// The `job` plugin's executable, which serves the stuck role. Unset, no
    /// review loop or stall is handed to it, and the round limit sends
    /// what's left to a fix and a judge.
    #[schemars(extend("x-spender" = true))]
    pub job: Option<PathBuf>,
}

/// The flow's configuration file, reread at each pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The machine's settings.
    #[schemars(extend("x-spender" = false))]
    pub settings: Settings,
    /// The authors whose PRs the flow works, each a `{login, id}` matched
    /// by its id; anyone else's goes to the owner as an outside
    /// contribution.
    #[schemars(extend("x-spender" = false))]
    pub trusted_authors: crate::account::Accounts,
    /// The plugins the flow starts its work with.
    #[schemars(extend("x-spender" = false))]
    pub plugins: Plugins,
    /// The engine, model and effort each plugin kind is asked to run with.
    #[schemars(extend("x-spender" = false), transform = kinds)]
    pub execution: BTreeMap<conary_core::plugin::Kind, conary_core::plugin::Choice>,
    /// The verifier of producers' evidence. Unset, permission to land waits.
    #[schemars(extend("x-spender" = false))]
    pub evidence: Option<Evidence>,
    /// The door that asks the reviewer for a late review where it takes no
    /// App's ask. Unset, the flow asks with its own comment everywhere.
    #[schemars(extend("x-spender" = false))]
    pub review_ask: Option<super::ask::ReviewAsk>,
}

/// Keys of `execution` are plugin kinds, as the plugin contract names them.
fn kinds(schema: &mut schemars::Schema) {
    let mut kind = schemars::schema_for!(conary_core::plugin::Kind);
    kind.remove("$schema");
    kind.remove("title");
    schema.insert("propertyNames".into(), kind.to_value());
}

impl Config {
    /// The one loader of a flow configuration file, for every reader of it:
    /// what it names as files is read here, at each load ([`Self::read_files`]).
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self = super::schema::load(&std::fs::read(path)?)?.0;
        config.read_files()?;
        Ok(config)
    }
    /// The settings a read of a PR goes by: the configuration's own, with
    /// the checks its evidence requires attested ([`Settings::required`]),
    /// taken from `evidence.require`, their one home, at each read.
    pub fn settings(&self) -> Settings {
        Settings {
            required: self
                .evidence
                .as_ref()
                .map_or_else(Vec::new, |e| e.require.clone()),
            ..self.settings.clone()
        }
    }
    /// Reads what the configuration names as files into what they hold:
    /// its seal keys, and its producer keys into [`Settings::producers`],
    /// so every reader in a pass trusts the same producers. A seal key file
    /// that doesn't read refuses the configuration, as every PR's verdicts
    /// are read with it. A producer keys file that doesn't read is kept as
    /// why ([`super::ProducerKeys::Unread`]): it stops only what needs it.
    pub(crate) fn read_files(&mut self) -> Result<()> {
        self.settings.read_key_files()?;
        self.settings.producers = match self.evidence.as_ref().and_then(|e| e.producers.as_ref()) {
            Some(path) => super::ProducerKeys::read(path),
            None => Default::default(),
        };
        Ok(())
    }
}
