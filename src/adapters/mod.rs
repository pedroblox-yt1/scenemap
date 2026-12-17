pub mod godot;

use crate::adapter::AdapterRegistry;

/// Returns the default registry populated with all built-in game engine adapters.
pub fn default_registry() -> AdapterRegistry {
    AdapterRegistry::new().with_adapter(Box::new(godot::GodotAdapter::new()))
}
