use std::sync::RwLock;

use dyna_accounts_contracts::{AccountProvider, ProviderCapability};
use nacho_kernel::KernelError;

#[derive(Debug, Clone)]
struct RegisteredProvider {
    plugin_id: String,
    provider: AccountProvider,
}

#[derive(Debug, Default)]
pub struct ProviderRegistry {
    entries: RwLock<Vec<RegisteredProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        plugin_id: String,
        provider: AccountProvider,
    ) -> Result<(), KernelError> {
        if plugin_id.trim().is_empty() || provider.id.trim().is_empty() {
            return Err(KernelError::plugin(
                "invalid_provider",
                "plugin_id and provider.id must not be empty",
            ));
        }
        let mut guard = self.write()?;
        if let Some(existing) = guard
            .iter_mut()
            .find(|entry| entry.provider.id == provider.id)
        {
            existing.plugin_id = plugin_id;
            existing.provider = provider;
        } else {
            guard.push(RegisteredProvider {
                plugin_id,
                provider,
            });
        }
        Ok(())
    }

    pub fn unregister_plugin(&self, plugin_id: &str) -> Result<usize, KernelError> {
        let mut guard = self.write()?;
        let before = guard.len();
        guard.retain(|entry| entry.plugin_id != plugin_id);
        Ok(before.saturating_sub(guard.len()))
    }

    pub fn list(&self) -> Result<Vec<AccountProvider>, KernelError> {
        let guard = self.read()?;
        Ok(guard.iter().map(|entry| entry.provider.clone()).collect())
    }

    pub fn get(&self, provider_id: &str) -> Result<Option<AccountProvider>, KernelError> {
        let guard = self.read()?;
        Ok(guard
            .iter()
            .find(|entry| entry.provider.id == provider_id)
            .map(|entry| entry.provider.clone()))
    }

    pub fn unique_services(&self) -> Result<Vec<String>, KernelError> {
        let guard = self.read()?;
        let mut out = Vec::new();
        for entry in guard.iter() {
            if !out.iter().any(|s| s == &entry.provider.service) {
                out.push(entry.provider.service.clone());
            }
        }
        Ok(out)
    }

    pub fn usage_services(&self) -> Result<Vec<(String, Vec<String>)>, KernelError> {
        let guard = self.read()?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for entry in guard.iter() {
            if !entry
                .provider
                .capabilities
                .contains(&ProviderCapability::Usage)
            {
                continue;
            }
            if let Some((_, ids)) = out.iter_mut().find(|(s, _)| s == &entry.provider.service) {
                ids.push(entry.provider.id.clone());
            } else {
                out.push((
                    entry.provider.service.clone(),
                    vec![entry.provider.id.clone()],
                ));
            }
        }
        Ok(out)
    }

    fn read(&self) -> Result<std::sync::RwLockReadGuard<'_, Vec<RegisteredProvider>>, KernelError> {
        self.entries
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "provider registry lock poisoned"))
    }

    fn write(
        &self,
    ) -> Result<std::sync::RwLockWriteGuard<'_, Vec<RegisteredProvider>>, KernelError> {
        self.entries
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "provider registry lock poisoned"))
    }
}
