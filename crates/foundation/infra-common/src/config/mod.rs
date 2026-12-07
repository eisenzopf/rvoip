/*!
Configuration System

This module provides a standardized configuration system for the RVOIP stack.
It includes:

- Configuration loading from files and environment variables
- Configuration providers for components
- Schema validation for configurations
- Support for dynamic configuration updates
- Redacted secrets ([`SecretString`], [`SecretRef`]) with `env:NAME` and
  bounded `NAME_FILE` resolution, and a redacted effective-config view
  ([`redacted_view`])
- An opt-in strict mode that rejects unknown configuration keys
  ([`ConfigLoader::with_strict_unknown_fields`])
*/

pub mod dynamic;
pub mod loader;
pub mod provider;
pub mod schema;
pub mod secret;

pub use dynamic::DynamicConfig;
pub use loader::ConfigLoader;
pub use provider::{ConfigProvider, ConfigSource};
pub use schema::SchemaValidator;
pub use secret::{
    read_secret_file, redacted_view, SecretError, SecretFilePolicy, SecretRef, SecretString,
    REDACTED,
};
