//! The machine: its id, its registration and its settings file.

use crate::typescript::TypeScriptModule;

pub mod connection;
pub mod editor;
pub mod id;
pub mod registration;
pub mod settings;
pub mod zone;

/// The topic's TypeScript modules.
pub(crate) const TYPESCRIPT_MODULES: &[&TypeScriptModule] = &[
    &connection::TYPESCRIPT_MODULE,
    &editor::TYPESCRIPT_MODULE,
    &id::TYPESCRIPT_MODULE,
    &registration::TYPESCRIPT_MODULE,
    &settings::TYPESCRIPT_MODULE,
];
