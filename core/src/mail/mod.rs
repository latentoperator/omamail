mod account;
pub(crate) mod action;
pub(crate) mod export;
pub(crate) mod list;
pub(crate) mod read;
mod read_links;
pub(crate) mod send;
mod types;

pub use account::resolve_account;
pub use types::{
    Account, ActRequest, AttachmentInput, ExportRequest, ListRequest, Mailbox, Mark, Provider,
    ReadRequest, SendRequest,
};

/// The native desktop host registers its Open-folder pin registry here. Only
/// Linux builds publish files, so only they carry live references.
#[cfg(target_os = "linux")]
pub use export::{PinSink, set_export_pin_sink};

/// The native desktop crate's handoff test runs this build's real writer
/// without an account or a provider. Compiled only for that test build
/// (`test-support`), never for the shipped library.
#[cfg(all(feature = "test-support", target_os = "linux"))]
#[doc(hidden)]
pub use export::write_export_for_test;

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod list_tests;

#[cfg(test)]
mod read_tests;

#[cfg(test)]
mod action_tests;

#[cfg(test)]
mod send_tests;

#[cfg(all(test, target_os = "linux"))]
mod export_tests;
