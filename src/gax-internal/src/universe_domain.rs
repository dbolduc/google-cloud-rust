// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use google_cloud_auth::credentials::Credentials;
use google_cloud_gax::client_builder::{Error, Result};

pub(crate) const DEFAULT_UNIVERSE_DOMAIN: &str = "googleapis.com";
const UNIVERSE_DOMAIN_VAR: &str = "GOOGLE_CLOUD_UNIVERSE_DOMAIN";

pub(crate) async fn resolve(
    universe_domain_client_override: Option<&str>,
    cred: &Credentials,
) -> Result<String> {
    let env_universe = read_env_universe_domain()?;
    let client_universe = env_universe
        .as_deref()
        .or(universe_domain_client_override)
        .unwrap_or(DEFAULT_UNIVERSE_DOMAIN);
    let client_universe = normalize_universe_domain(client_universe)
        .ok_or_else(|| Error::transport("invalid universe domain"))?;

    if let Some(cred_universe) = cred.try_universe_domain().await.map_err(Error::cred)? {
        let cred_universe = normalize_universe_domain(&cred_universe)
            .ok_or_else(|| Error::cred("invalid credential universe domain"))?;
        if cred_universe != client_universe {
            return Err(Error::universe_domain_mismatch(
                &client_universe,
                &cred_universe,
            ));
        }
    }

    Ok(client_universe)
}

fn read_env_universe_domain() -> Result<Option<String>> {
    match std::env::var(UNIVERSE_DOMAIN_VAR) {
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e @ std::env::VarError::NotUnicode(_)) => Err(Error::transport(e)),
    }
}

fn normalize_universe_domain(raw: &str) -> Option<String> {
    let domain = raw.trim();
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    if domain.is_empty()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || domain.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | ':' | '?' | '#')
        })
    {
        return None;
    }
    Some(domain.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use google_cloud_auth::credentials::{CacheableResource, CredentialsProvider};
    use google_cloud_auth::errors::CredentialsError;
    use http::{Extensions, HeaderMap};
    use scoped_env::ScopedEnv;
    use serial_test::serial;
    use test_case::test_case;

    type TestResult = anyhow::Result<()>;
    type AuthResult<T> = std::result::Result<T, CredentialsError>;

    mockall::mock! {
        #[derive(Debug)]
        Credentials {}

        impl CredentialsProvider for Credentials {
            async fn headers(&self, extensions: Extensions) -> AuthResult<CacheableResource<HeaderMap>>;
            async fn universe_domain(&self) -> Option<String>;
        }
    }

    fn mock_credentials(universe_domain: Option<&str>) -> Credentials {
        let mut provider = MockCredentials::new();
        let universe_domain = universe_domain.map(|s| s.to_string());
        provider
            .expect_universe_domain()
            .returning(move || universe_domain.clone());
        Credentials::from(provider)
    }

    #[test_case("googleapis.com", Some("googleapis.com"); "canonical")]
    #[test_case("  MY-TPC.COM. \t", Some("my-tpc.com"); "trimmed lowercased trailing dot")]
    #[test_case("", None; "empty")]
    #[test_case("   ", None; "whitespace only")]
    #[test_case(".", None; "single dot")]
    #[test_case("my-tpc.com..", None; "double trailing dot")]
    #[test_case(".my-tpc.com", None; "leading dot")]
    #[test_case("my..tpc.com", None; "empty label")]
    #[test_case("my tpc.com", None; "internal whitespace")]
    #[test_case("my-tpc.com\r\nX-Evil: 1", None; "control chars")]
    #[test_case("my-tpc.com/path", None; "slash")]
    #[test_case("my-tpc.com\\path", None; "backslash")]
    #[test_case("my-tpc.com@evil.com", None; "userinfo")]
    #[test_case("my-tpc.com:8443", None; "port")]
    #[test_case("my-tpc.com?a=b", None; "query")]
    #[test_case("my-tpc.com#frag", None; "fragment")]
    fn test_normalize_universe_domain(raw: &str, expected: Option<&str>) {
        assert_eq!(normalize_universe_domain(raw).as_deref(), expected);
    }

    #[tokio::test]
    #[test_case(None, None, None, DEFAULT_UNIVERSE_DOMAIN; "default")]
    #[test_case(Some("universe.com"), None, Some("universe.com"), "universe.com"; "env var only")]
    #[test_case(None, Some("universe.com"), Some("universe.com"), "universe.com"; "client override only")]
    #[test_case(Some("universe.com"), Some("universe.com"), Some("universe.com"), "universe.com"; "all")]
    #[test_case(Some("env.com"), Some("client.com"), Some("env.com"), "env.com"; "env var overrides client override")]
    #[test_case(Some(""), None, Some(DEFAULT_UNIVERSE_DOMAIN), DEFAULT_UNIVERSE_DOMAIN; "empty env var falls back to default")]
    #[test_case(Some(""), Some("universe.com"), Some("universe.com"), "universe.com"; "empty env var falls back to client override")]
    #[test_case(Some("  UNIVERSE.COM. "), None, Some("universe.com"), "universe.com"; "env var normalized")]
    #[test_case(None, Some("Universe.Com."), Some("UNIVERSE.COM"), "universe.com"; "client override and cred normalized")]
    #[test_case(None, Some("GOOGLEAPIS.COM."), Some(DEFAULT_UNIVERSE_DOMAIN), DEFAULT_UNIVERSE_DOMAIN; "normalized GDU matches default cred")]
    #[serial]
    async fn universe_domain_resolve_success(
        env_domain: Option<&str>,
        client_override: Option<&str>,
        cred_domain: Option<&str>,
        expected: &str,
    ) -> TestResult {
        let _env = match env_domain {
            Some(domain) => ScopedEnv::set(UNIVERSE_DOMAIN_VAR, domain),
            None => ScopedEnv::remove(UNIVERSE_DOMAIN_VAR),
        };
        let cred = mock_credentials(cred_domain);

        let universe_domain = resolve(client_override, &cred).await?;
        assert_eq!(universe_domain.as_str(), expected, "{universe_domain:?}");

        Ok(())
    }

    #[tokio::test]
    #[test_case(None, None, Some("universe.com"); "credentials only")]
    #[test_case(None, Some("test.com"), Some("universe.com"); "client override mismatch")]
    #[test_case(Some("test.com"), None, Some("universe.com"); "env var override mismatch")]
    #[test_case(None, Some("universe.com"), Some(DEFAULT_UNIVERSE_DOMAIN); "client override only mismatch")]
    #[test_case(Some(""), None, Some("universe.com"); "empty env var defaults to GDU and mismatches custom cred")]
    #[test_case(None, Some("TEST.COM."), Some("UNIVERSE.COM."); "normalized mismatch")]
    #[serial]
    async fn universe_domain_resolve_failure(
        env_domain: Option<&str>,
        client_override: Option<&str>,
        cred_domain: Option<&str>,
    ) -> TestResult {
        let _env = match env_domain {
            Some(domain) => ScopedEnv::set(UNIVERSE_DOMAIN_VAR, domain),
            None => ScopedEnv::remove(UNIVERSE_DOMAIN_VAR),
        };
        let cred = mock_credentials(cred_domain);

        let err = resolve(client_override, &cred).await.unwrap_err();
        assert!(err.is_universe_domain_mismatch(), "{err:?}");
        let expected_client = normalize_universe_domain(
            env_domain
                .filter(|s| !s.is_empty())
                .or(client_override)
                .unwrap_or(DEFAULT_UNIVERSE_DOMAIN),
        )
        .unwrap();
        let expected_cred = normalize_universe_domain(cred_domain.unwrap()).unwrap();
        let msg = err.to_string();
        assert!(
            msg.contains(&expected_client) && msg.contains(&expected_cred),
            "{msg}"
        );

        Ok(())
    }

    #[tokio::test]
    #[test_case(None, Some(""), None, true; "empty client override")]
    #[test_case(Some("   "), None, None, true; "whitespace env var")]
    #[test_case(None, Some("tpc.example/path"), None, true; "malformed client override")]
    #[test_case(None, None, Some(""), false; "empty cred domain")]
    #[test_case(None, None, Some("tpc.example/path"), false; "malformed cred domain")]
    #[serial]
    async fn universe_domain_resolve_invalid(
        env_domain: Option<&str>,
        client_override: Option<&str>,
        cred_domain: Option<&str>,
        expect_transport: bool,
    ) -> TestResult {
        let _env = match env_domain {
            Some(domain) => ScopedEnv::set(UNIVERSE_DOMAIN_VAR, domain),
            None => ScopedEnv::remove(UNIVERSE_DOMAIN_VAR),
        };
        let cred = mock_credentials(cred_domain);

        let err = resolve(client_override, &cred).await.unwrap_err();
        if expect_transport {
            assert!(err.is_transport(), "{err:?}");
        } else {
            assert!(err.is_default_credentials(), "{err:?}");
        }

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn universe_domain_resolve_non_utf8_env_fails_closed() -> TestResult {
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = std::ffi::OsStr::from_bytes(b"my-tpc.\xff.com");
        let _env = ScopedEnv::set(std::ffi::OsStr::new(UNIVERSE_DOMAIN_VAR), non_utf8);
        let cred = mock_credentials(None);

        let err = resolve(None, &cred).await.unwrap_err();
        assert!(err.is_transport(), "{err:?}");

        Ok(())
    }

    #[tokio::test]
    #[test_case(None; "default universe")]
    #[test_case(Some("universe.com"); "custom universe env var")]
    #[serial]
    async fn universe_domain_resolve_credentials_error(env_domain: Option<&str>) -> TestResult {
        #[derive(Debug)]
        struct ErrorUniverseCredentials;

        impl CredentialsProvider for ErrorUniverseCredentials {
            async fn headers(
                &self,
                _extensions: Extensions,
            ) -> AuthResult<CacheableResource<HeaderMap>> {
                unreachable!()
            }

            async fn universe_domain(&self) -> Option<String> {
                None
            }

            async fn try_universe_domain(&self) -> AuthResult<Option<String>> {
                Err(CredentialsError::from_msg(true, "mds unavailable"))
            }
        }

        let _env = match env_domain {
            Some(domain) => ScopedEnv::set(UNIVERSE_DOMAIN_VAR, domain),
            None => ScopedEnv::remove(UNIVERSE_DOMAIN_VAR),
        };
        let cred = Credentials::from(ErrorUniverseCredentials);

        let err = resolve(None, &cred).await.unwrap_err();
        assert!(err.is_default_credentials(), "{err:?}");

        Ok(())
    }

    #[tokio::test]
    #[test_case(None, None, DEFAULT_UNIVERSE_DOMAIN; "default universe")]
    #[test_case(Some(""), None, DEFAULT_UNIVERSE_DOMAIN; "empty env var defaults to GDU")]
    #[test_case(None, Some("universe.com"), "universe.com"; "custom client override")]
    #[test_case(None, Some("  UNIVERSE.COM. "), "universe.com"; "normalized client override")]
    #[test_case(Some("universe.com"), None, "universe.com"; "custom env var")]
    #[serial]
    async fn universe_domain_resolve_credentials_none(
        env_domain: Option<&str>,
        client_override: Option<&str>,
        expected: &str,
    ) -> TestResult {
        #[derive(Debug)]
        struct NoUniverseCredentials;

        impl CredentialsProvider for NoUniverseCredentials {
            async fn headers(
                &self,
                _extensions: Extensions,
            ) -> AuthResult<CacheableResource<HeaderMap>> {
                unreachable!()
            }

            async fn try_universe_domain(&self) -> AuthResult<Option<String>> {
                Ok(None)
            }
        }

        let _env = match env_domain {
            Some(domain) => ScopedEnv::set(UNIVERSE_DOMAIN_VAR, domain),
            None => ScopedEnv::remove(UNIVERSE_DOMAIN_VAR),
        };
        let cred = Credentials::from(NoUniverseCredentials);

        let universe_domain = resolve(client_override, &cred).await?;
        assert_eq!(universe_domain, expected);

        Ok(())
    }

    #[cfg(feature = "_internal-http-client")]
    #[tokio::test]
    #[serial]
    async fn universe_domain_resolve_matches_host_helpers() -> TestResult {
        let _env = ScopedEnv::remove(UNIVERSE_DOMAIN_VAR);
        let cred = mock_credentials(Some("my-tpc.com."));
        let ud = resolve(Some("  MY-TPC.COM. "), &cred).await?;
        assert_eq!(ud, "my-tpc.com");
        assert!(crate::host::is_service_host_in_universe(
            "storage.my-tpc.com",
            "https://storage.googleapis.com",
            &ud,
        ));
        assert_eq!(
            crate::host::header(None, "https://storage.googleapis.com", &ud)?,
            "storage.my-tpc.com"
        );
        Ok(())
    }
}
