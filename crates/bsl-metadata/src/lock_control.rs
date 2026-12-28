//! How a configuration and its objects lock data.

use serde::{Deserialize, Serialize};

use crate::Configuration;

/// `РежимУправленияБлокировкойДанных` of a configuration or of one object. Only a configuration
/// has the mixed mode, in which every object states its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DataLockControlMode {
    Automatic,
    Managed,
    AutomaticAndManaged,
}

impl DataLockControlMode {
    /// The value as the Designer and EDT write it; `None` for anything else.
    pub fn from_source(text: &str) -> Option<Self> {
        match text.trim() {
            "Automatic" => Some(Self::Automatic),
            "Managed" => Some(Self::Managed),
            "AutomaticAndManaged" => Some(Self::AutomaticAndManaged),
            _ => None,
        }
    }
}

impl Configuration {
    /// How the configuration locks data; `None` when the header does not state it.
    pub fn data_lock_control_mode(&self) -> Option<DataLockControlMode> {
        self.data_lock_control_mode
    }

    pub fn set_data_lock_control_mode(&mut self, mode: Option<DataLockControlMode>) {
        self.data_lock_control_mode = mode;
    }
}
