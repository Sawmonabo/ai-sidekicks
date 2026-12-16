//! The plugin browser's reads and changes share the skill and agent libraries' installation.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_agent::plugin::PluginLibrary;
use sidekicks_contracts::plugin::{
    PluginAppList, PluginCatalogList, PluginInstall, PluginInstalledList, PluginMarketplaceAdd,
    PluginMarketplaceRemove, PluginOptionsRead, PluginOptionsUpdate, PluginRead, PluginUninstall,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

/// Registers each plugin method against the daemon's shared library.
pub(crate) fn register_plugin_methods(
    registry: &mut MethodRegistryBuilder,
    library: &Arc<PluginLibrary>,
) -> Result<(), RegistrationError> {
    macro_rules! register {
        ($method:ty, $handler:ident) => {{
            let service = Arc::clone(library);
            registry.register::<$method, _>(move |request, _: HandlerContext| {
                let service = Arc::clone(&service);
                async move { service.$handler(request).await }.boxed()
            })?;
        }};
    }
    register!(PluginCatalogList, catalog);
    register!(PluginInstalledList, installed);
    register!(PluginRead, read);
    register!(PluginInstall, install);
    register!(PluginUninstall, uninstall);
    register!(PluginMarketplaceAdd, add_marketplace);
    register!(PluginMarketplaceRemove, remove_marketplace);
    register!(PluginOptionsRead, read_options);
    register!(PluginOptionsUpdate, update_options);
    register!(PluginAppList, apps);
    Ok(())
}
