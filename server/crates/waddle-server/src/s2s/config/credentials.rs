//! The certificate chain and private key each local domain presents, and
//! their reload while the process runs.
//!
//! Certificates are renewed long before a deployment restarts, and a tenant
//! onboarded after the server started gets its certificate when its issuer
//! is done, not before. Both are served by re-reading the files named by
//! `credentials`: a stream takes the credentials current when it starts, and
//! streams already established keep theirs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::InconsistentKeys;
use waddle_xmpp::identity::CanonicalDomain;

use super::document::CredentialDocument;
use super::error::{ConfigError, ConfigSection};
use super::limits::MAX_LOCAL_DOMAINS;
use super::load::MaterialReader;
use crate::s2s::verify::{TlsConfigError, TlsSettings};

/// Where one domain's credentials are read from.
struct Source {
    index: usize,
    domain: CanonicalDomain,
    certificate_chain: PathBuf,
    private_key: PathBuf,
    /// The domain starts without credentials, and without failing the load,
    /// when its files are missing or unusable.
    optional: bool,
}

/// The credentials in use, by local domain.
pub(super) struct CredentialStore {
    sources: Vec<Source>,
    live: RwLock<BTreeMap<CanonicalDomain, Arc<CertifiedKey>>>,
}

impl CredentialStore {
    /// Read every entry of `documents`. A required entry that does not load
    /// fails the whole snapshot; an `optional` one leaves its domain without
    /// credentials, so the domain is not served until a reload finds them.
    /// Every local domain needs an entry.
    pub(super) async fn load(
        documents: &[CredentialDocument],
        local_domains: &[CanonicalDomain],
        reader: &mut MaterialReader,
        settings: &TlsSettings,
    ) -> Result<Self, ConfigError> {
        let section = ConfigSection::Credentials;
        if documents.len() > MAX_LOCAL_DOMAINS {
            return Err(ConfigError::TooManyEntries(section));
        }
        let mut sources: Vec<Source> = Vec::with_capacity(documents.len());
        for (index, document) in documents.iter().enumerate() {
            let domain = CanonicalDomain::prepare(&document.domain).map_err(|error| {
                ConfigError::InvalidDomain {
                    section,
                    index,
                    error,
                }
            })?;
            if !local_domains.contains(&domain) {
                return Err(ConfigError::UnservedCredentials { index });
            }
            if sources.iter().any(|source| source.domain == domain) {
                return Err(ConfigError::Duplicate { section, index });
            }
            sources.push(Source {
                index,
                domain,
                certificate_chain: document.certificate_chain.clone(),
                private_key: document.private_key.clone(),
                optional: document.optional,
            });
        }
        if let Some(index) = local_domains
            .iter()
            .position(|domain| !sources.iter().any(|source| &source.domain == domain))
        {
            return Err(ConfigError::MissingCredentials { index });
        }

        let mut live = BTreeMap::new();
        for source in &sources {
            match source.read(reader, settings).await {
                Ok(certified) => {
                    live.insert(source.domain.clone(), certified);
                }
                Err(error) if source.optional => {
                    tracing::warn!(
                        entry = source.index,
                        %error,
                        "optional S2S credentials are not loaded; the domain is not served until they are"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            sources,
            live: RwLock::new(live),
        })
    }

    /// Whether `domain` has credentials now.
    pub(super) fn contains(&self, domain: &CanonicalDomain) -> bool {
        self.read().contains_key(domain)
    }

    /// The credentials `domain` presents now.
    pub(super) fn get(&self, domain: &CanonicalDomain) -> Option<Arc<CertifiedKey>> {
        self.read().get(domain).cloned()
    }

    /// Re-read every entry. What loads replaces what is in use; what does
    /// not load changes nothing. Returns the domains whose leaf certificate
    /// changed or that gained credentials.
    pub(super) async fn reload(&self, settings: &TlsSettings) -> Vec<CanonicalDomain> {
        let mut reader = MaterialReader::default();
        let mut changed = Vec::new();
        for source in &self.sources {
            let certified = match source.read(&mut reader, settings).await {
                Ok(certified) => certified,
                Err(error) => {
                    let had = self.contains(&source.domain);
                    if had {
                        tracing::warn!(
                            entry = source.index,
                            %error,
                            "S2S credentials failed to reload; the previous ones stay in use"
                        );
                    } else {
                        tracing::debug!(entry = source.index, %error, "S2S credentials are not available yet");
                    }
                    continue;
                }
            };
            let same = self
                .get(&source.domain)
                .is_some_and(|current| current.cert.first() == certified.cert.first());
            if !same {
                self.write().insert(source.domain.clone(), certified);
                changed.push(source.domain.clone());
            }
        }
        changed
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<CanonicalDomain, Arc<CertifiedKey>>> {
        self.live
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }

    fn write(
        &self,
    ) -> std::sync::RwLockWriteGuard<'_, BTreeMap<CanonicalDomain, Arc<CertifiedKey>>> {
        self.live
            .write()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }
}

impl Source {
    async fn read(
        &self,
        reader: &mut MaterialReader,
        settings: &TlsSettings,
    ) -> Result<Arc<CertifiedKey>, ConfigError> {
        let section = ConfigSection::Credentials;
        let index = self.index;
        let chain_pem = reader.read(&self.certificate_chain, section).await?;
        let chain = CertificateDer::pem_slice_iter(&chain_pem[..])
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ConfigError::NoPem {
                section,
                expected: "certificate",
            })?;
        if chain.is_empty() {
            return Err(ConfigError::EmptyCertificateChain { index });
        }
        let key_pem = reader.read(&self.private_key, section).await?;
        let key = PrivateKeyDer::from_pem_slice(&key_pem[..])
            .map_err(|_| ConfigError::InvalidPrivateKey { index })?;
        let signing_key = settings
            .provider()
            .key_provider
            .load_private_key(key)
            .map_err(|_| ConfigError::InvalidPrivateKey { index })?;
        let certified = CertifiedKey::new(chain, signing_key);
        match certified.keys_match() {
            Ok(()) | Err(rustls::Error::InconsistentKeys(InconsistentKeys::Unknown)) => {}
            Err(rustls::Error::InconsistentKeys(InconsistentKeys::KeyMismatch)) => {
                return Err(ConfigError::Credentials {
                    index,
                    error: TlsConfigError::KeyMismatch,
                })
            }
            Err(error) => {
                return Err(ConfigError::Credentials {
                    index,
                    error: TlsConfigError::Credentials(error),
                })
            }
        }
        Ok(Arc::new(certified))
    }
}
