//! Application & macOS-build compatibility profiles keyed by
//! `(bundle_id, app_version, os_build, backend)` (Phase 6).

use serde::{Deserialize, Serialize};

use crate::execution::BackgroundBackend;

/// Lookup key for a compatibility profile entry.
/// `None` in `app_version` or `os_build` acts as a wildcard matching any version/build.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CompatKey {
    pub bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_build: Option<String>,
    pub backend: BackgroundBackend,
}

/// Measured or known capability of a `(bundle_id, app_version, os_build, backend)` tuple.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompatCapability {
    Supported,
    Degraded { note: String },
    RequiresForeground { reason: String },
    Unsupported { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatProfile {
    pub key: CompatKey,
    pub capability: CompatCapability,
}

/// Registry of known macOS app/backend compatibility profiles with deterministic specificity
/// resolution:
/// 1. Exact `(bundle_id, Some(app_version), Some(os_build), backend)`
/// 2. `(bundle_id, Some(app_version), None, backend)`
/// 3. `(bundle_id, None, Some(os_build), backend)`
/// 4. `(bundle_id, None, None, backend)`
/// 5. Fallback default for the backend (`Accessibility` / `PublicPidEvents` -> `Supported`,
///    `ExperimentalSkyLight` -> `RequiresForeground` unless explicitly verified).
#[derive(Clone, Debug, Default)]
pub struct CompatRegistry {
    profiles: Vec<CompatProfile>,
}

impl CompatRegistry {
    pub fn new(profiles: Vec<CompatProfile>) -> Self {
        Self { profiles }
    }

    /// Built-in baseline compatibility profiles for macOS desktop apps.
    pub fn builtin() -> Self {
        Self::new(vec![
            CompatProfile {
                key: CompatKey {
                    bundle_id: "com.apple.TextEdit".into(),
                    app_version: None,
                    os_build: None,
                    backend: BackgroundBackend::Accessibility,
                },
                capability: CompatCapability::Supported,
            },
            CompatProfile {
                key: CompatKey {
                    bundle_id: "com.apple.TextEdit".into(),
                    app_version: None,
                    os_build: None,
                    backend: BackgroundBackend::PublicPidEvents,
                },
                capability: CompatCapability::Supported,
            },
            CompatProfile {
                key: CompatKey {
                    bundle_id: "com.apple.finder".into(),
                    app_version: None,
                    os_build: None,
                    backend: BackgroundBackend::PublicPidEvents,
                },
                capability: CompatCapability::Degraded {
                    note: "Finder rename/drag shortcuts require explicit foreground on some views"
                        .into(),
                },
            },
            CompatProfile {
                key: CompatKey {
                    bundle_id: "com.roblox.RobloxStudio".into(),
                    app_version: None,
                    os_build: None,
                    backend: BackgroundBackend::PublicPidEvents,
                },
                capability: CompatCapability::RequiresForeground {
                    reason: "Qt custom-drawn viewport panels ignore background PID pointer events"
                        .into(),
                },
            },
            CompatProfile {
                key: CompatKey {
                    bundle_id: "com.brave.Browser".into(),
                    app_version: None,
                    os_build: None,
                    backend: BackgroundBackend::Accessibility,
                },
                capability: CompatCapability::Degraded {
                    note: "Browsers are observe-only by default in Axle policy".into(),
                },
            },
        ])
    }

    pub fn resolve(
        &self,
        bundle_id: &str,
        app_version: Option<&str>,
        os_build: Option<&str>,
        backend: BackgroundBackend,
    ) -> CompatCapability {
        let mut best: Option<(u8, &CompatCapability)> = None;
        for p in &self.profiles {
            if p.key.backend != backend || !p.key.bundle_id.eq_ignore_ascii_case(bundle_id) {
                continue;
            }
            let ver_score = match (&p.key.app_version, app_version) {
                (Some(pv), Some(av)) if pv == av => 2,
                (None, _) => 1,
                _ => continue,
            };
            let os_score = match (&p.key.os_build, os_build) {
                (Some(po), Some(ao)) if po == ao => 2,
                (None, _) => 1,
                _ => continue,
            };
            let score = ver_score * 4 + os_score;
            if best.is_none_or(|(bs, _)| score > bs) {
                best = Some((score, &p.capability));
            }
        }
        if let Some((_, cap)) = best {
            return cap.clone();
        }
        match backend {
            BackgroundBackend::Accessibility | BackgroundBackend::PublicPidEvents => {
                CompatCapability::Supported
            }
            BackgroundBackend::ExperimentalSkyLight => CompatCapability::RequiresForeground {
                reason: "experimental SkyLight backend has no verified profile for this app/OS build"
                    .into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compat_registry_resolves_most_specific_profile_first() {
        let mut reg = CompatRegistry::builtin();
        reg.profiles.push(CompatProfile {
            key: CompatKey {
                bundle_id: "com.roblox.RobloxStudio".into(),
                app_version: Some("0.650".into()),
                os_build: Some("26A100".into()),
                backend: BackgroundBackend::PublicPidEvents,
            },
            capability: CompatCapability::Degraded {
                note: "version-pinned override".into(),
            },
        });

        // Exact version + OS build wins over bundle wildcard.
        assert_eq!(
            reg.resolve(
                "com.roblox.RobloxStudio",
                Some("0.650"),
                Some("26A100"),
                BackgroundBackend::PublicPidEvents
            ),
            CompatCapability::Degraded {
                note: "version-pinned override".into()
            }
        );
        // Different build falls back to bundle wildcard.
        assert!(matches!(
            reg.resolve(
                "com.roblox.RobloxStudio",
                Some("0.651"),
                Some("26A100"),
                BackgroundBackend::PublicPidEvents
            ),
            CompatCapability::RequiresForeground { .. }
        ));
        // Unknown app defaults to Supported for Accessibility, RequiresForeground for ExperimentalSkyLight.
        assert_eq!(
            reg.resolve(
                "com.example.Unknown",
                None,
                None,
                BackgroundBackend::Accessibility
            ),
            CompatCapability::Supported
        );
        assert!(matches!(
            reg.resolve(
                "com.example.Unknown",
                None,
                None,
                BackgroundBackend::ExperimentalSkyLight
            ),
            CompatCapability::RequiresForeground { .. }
        ));
    }
}
