//! Who decides about the service of one supervisor.
//!
//! Disabling a definition stops what `immortaldir` launched and nothing that an
//! operator runs on purpose. The supervisor itself carries the answer, because a
//! record beside it can be missing, or be of the supervisor before it:
//!
//! ```text
//! started by hand ------------------------------------------> Operator
//! launched by immortaldir -> Manager --disable--> Disabled --start--> Released
//! ```
//!
//! Only the supervisor that replaces it once the definition is enabled again is
//! `Manager` anew.

use crate::control::Operation;

/// Who decides about a service, as its supervisor reports it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Ownership {
    /// Somebody other than `immortaldir` started the supervisor.
    #[default]
    Operator,
    /// `immortaldir` launched it, and stops it when its definition is disabled.
    Manager,
    /// `immortaldir` disabled the service, and nobody started it since.
    Disabled,
    /// An operator started the service after it had been disabled.
    Released,
}

impl Ownership {
    /// Stable lowercase output name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Manager => "manager",
            Self::Disabled => "disabled",
            Self::Released => "released",
        }
    }

    /// Ownership once `operation` was accepted.
    pub(crate) const fn after(self, operation: Operation) -> Self {
        match (self, operation) {
            (Self::Manager, Operation::Disable) => Self::Disabled,
            (Self::Disabled, Operation::Start | Operation::Once | Operation::Restart) => {
                Self::Released
            }
            _ => self,
        }
    }

    pub(crate) const fn code(self) -> u16 {
        match self {
            Self::Operator => 0,
            Self::Manager => 1,
            Self::Disabled => 2,
            Self::Released => 3,
        }
    }

    pub(crate) const fn from_code(code: u16) -> Option<Self> {
        match code {
            0 => Some(Self::Operator),
            1 => Some(Self::Manager),
            2 => Some(Self::Disabled),
            3 => Some(Self::Released),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Operation, Ownership};

    const ALL: [Ownership; 4] = [
        Ownership::Operator,
        Ownership::Manager,
        Ownership::Disabled,
        Ownership::Released,
    ];

    #[test]
    fn ownership_codes_round_trip_and_reject_unknown_values() {
        for ownership in ALL {
            assert_eq!(Ownership::from_code(ownership.code()), Some(ownership));
        }
        assert_eq!(Ownership::from_code(4), None);
    }

    /// A service can only be released after it was disabled: stopping and
    /// starting an enabled one leaves it to the manager.
    #[test]
    fn only_a_start_after_a_disable_releases_a_service() {
        for start in [Operation::Start, Operation::Once, Operation::Restart] {
            let manager = Ownership::Manager;
            assert_eq!(manager.after(Operation::Stop).after(start), manager);
            assert_eq!(
                manager.after(Operation::Disable).after(start),
                Ownership::Released
            );
        }
        for other in [
            Operation::Status,
            Operation::Stop,
            Operation::Signal,
            Operation::Disable,
        ] {
            assert_eq!(Ownership::Disabled.after(other), Ownership::Disabled);
        }
        for settled in [Ownership::Operator, Ownership::Released] {
            for operation in [Operation::Start, Operation::Disable] {
                assert_eq!(settled.after(operation), settled);
            }
        }
    }
}
