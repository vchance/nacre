//! What the firmware says of UEFI Secure Boot, and so whether the unsigned
//! options file beside the kernel may be read (`docs/design-signed-boot.md`
//! 2.4). A decision over what four variables answered, with no hardware in it.
//!
//! The variable `SecureBoot` decides. The other three only say why it is off,
//! or show that a missing `SecureBoot` is not what it seems.

use core::fmt;

/// `EFI_NOT_FOUND`.
pub const NOT_FOUND: u64 = 1 << 63 | 14;
/// `EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS`: the
/// attributes the specification gives all four (UEFI 2.10, section 3.3).
pub const ATTRIBUTES: u32 = 0b110;

/// What `GetVariable` answered for one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variable {
    /// `EFI_NOT_FOUND`.
    Missing,
    /// Any other status that is not success.
    Failed(u64),
    /// There, but not one byte with `ATTRIBUTES` that is 0 or 1.
    Malformed,
    Is(bool),
}

impl Variable {
    /// From the status, and the size, attributes and first byte that came with
    /// it, which count only on success.
    pub fn answered(status: u64, size: usize, attributes: u32, value: u8) -> Variable {
        match (status, size, attributes, value) {
            (0, 1, ATTRIBUTES, 0) => Variable::Is(false),
            (0, 1, ATTRIBUTES, 1) => Variable::Is(true),
            (0, ..) => Variable::Malformed,
            (NOT_FOUND, ..) => Variable::Missing,
            (status, ..) => Variable::Failed(status),
        }
    }
}

/// The four variables, as they answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answers {
    pub secure_boot: Variable,
    pub setup_mode: Variable,
    pub audit_mode: Variable,
    pub deployed_mode: Variable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    On,
    Off(Off),
    /// It cannot be told, and counts as on.
    Unreadable(Unreadable),
}

/// Why it is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    /// None of the four variables exists.
    NoSupport,
    SetupMode,
    AuditMode,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
    /// The firmware gave no runtime services table.
    NoService,
    /// `GetVariable` failed for `SecureBoot`.
    Status(u64),
    /// `SecureBoot` is not one byte, 0 or 1, with the right attributes.
    Malformed,
    /// There is no `SecureBoot`, but another of the four is there or fails.
    MissingAlone,
}

impl State {
    /// The reference verifier (edk2, `DxeImageVerificationHandler`) lets every
    /// image run in two cases only: `SecureBoot` is not found, or it is 0 with
    /// exactly `ATTRIBUTES`. Those two are `Off` here, and nothing else is.
    pub fn of(answers: &Answers) -> State {
        match answers.secure_boot {
            Variable::Is(true) => State::On,
            Variable::Is(false) => State::Off(if answers.audit_mode == Variable::Is(true) {
                Off::AuditMode
            } else if answers.setup_mode == Variable::Is(true) {
                Off::SetupMode
            } else {
                Off::Disabled
            }),
            Variable::Missing => {
                let others = [answers.setup_mode, answers.audit_mode, answers.deployed_mode];
                if others == [Variable::Missing; 3] {
                    State::Off(Off::NoSupport)
                } else {
                    State::Unreadable(Unreadable::MissingAlone)
                }
            }
            Variable::Malformed => State::Unreadable(Unreadable::Malformed),
            Variable::Failed(status) => State::Unreadable(Unreadable::Status(status)),
        }
    }

    /// Whether a file nobody signed may be opened.
    pub fn allows_unsigned(&self) -> bool {
        matches!(self, State::Off(_))
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            State::On => f.write_str("on"),
            State::Off(Off::NoSupport) => f.write_str("off (this firmware has none)"),
            State::Off(Off::SetupMode) => f.write_str("off (setup mode: no platform key)"),
            State::Off(Off::AuditMode) => f.write_str("off (audit mode)"),
            State::Off(Off::Disabled) => f.write_str("off"),
            State::Unreadable(why) => {
                f.write_str("unreadable, taken as on (")?;
                match why {
                    Unreadable::NoService => f.write_str("no runtime services")?,
                    Unreadable::Status(status) => write!(f, "SecureBoot: status {status:#x}")?,
                    Unreadable::Malformed => f.write_str("SecureBoot is malformed")?,
                    Unreadable::MissingAlone => f.write_str("SecureBoot is missing, its companions are not")?,
                }
                f.write_str(")")
            }
        }
    }
}
