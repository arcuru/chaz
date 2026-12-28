use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use url::{Host, Url};

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Api {
    Chat,
    Responses,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Egress {
    Direct,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
    pub backend: String,
    pub base: String,
    pub api: Api,
    pub models: Vec<String>,
    pub egress: Egress,
}

pub(crate) struct Request<'a> {
    pub backend: &'a str,
    pub base: &'a str,
    pub api: Api,
    pub model: &'a str,
    pub egress: Option<Egress>,
    pub redirect: bool,
    pub overrides: bool,
}

impl Route {
    pub(crate) fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        valid_name(&self.backend)
            && valid_base(&self.base)
            && !self.models.is_empty()
            && self
                .models
                .iter()
                .all(|model| valid_name(model) && seen.insert(model.as_str()))
    }

    pub(crate) fn allows(&self, request: &Request<'_>) -> bool {
        !request.redirect
            && !request.overrides
            && request.backend == self.backend
            && request.base == self.base
            && request.api == self.api
            && request.egress == Some(self.egress)
            && self.models.iter().any(|model| model == request.model)
            && self.valid()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_base(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("https://") else {
        return false;
    };
    // Exclude userinfo, escapes, query/fragment, and characters the parser may rewrite.
    if !rest
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':' | b'/'))
    {
        return false;
    }
    let Ok(url) = Url::parse(base) else {
        return false;
    };
    let Some(Host::Domain(host)) = url.host() else {
        return false;
    };
    // Round-trip equality rejects dot segments, default ports, and other aliases.
    url.as_str() == base
        && url.port() != Some(0)
        && host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && !url.path().contains(':')
        && !url.path().contains("//")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://api.example.invalid:8443/api/v1";

    fn route() -> Route {
        Route {
            backend: "example".into(),
            base: BASE.into(),
            api: Api::Chat,
            models: vec!["example/model".into(), "other:model".into()],
            egress: Egress::Direct,
        }
    }

    fn request() -> Request<'static> {
        Request {
            backend: "example",
            base: BASE,
            api: Api::Chat,
            model: "example/model",
            egress: Some(Egress::Direct),
            redirect: false,
            overrides: false,
        }
    }

    #[test]
    fn allows_only_exact_direct_requests() {
        let route = route();
        assert!(route.allows(&request()));
        assert!(route.allows(&Request {
            model: "other:model",
            ..request()
        }));
        for denied in [
            Request {
                backend: "Example",
                ..request()
            },
            Request {
                base: "https://api.example.invalid:8443/api/v1/",
                ..request()
            },
            Request {
                model: "example/Model",
                ..request()
            },
        ] {
            assert!(!route.allows(&denied));
        }
    }

    #[test]
    fn requires_canonical_https_dns_base() {
        for base in [
            BASE,
            "https://api.example.invalid/",
            "https://api.example.invalid/v1",
        ] {
            assert!(valid_base(base), "{base}");
        }
        for base in [
            "http://api.example.invalid/v1",
            "https:///api.example.invalid/v1",
            "https://API.example.invalid/v1",
            "https://api.example.invalid./v1",
            "https://api_example.invalid/v1",
            "https://-api.example.invalid/v1",
            "https://example/v1",
            "https://192.0.2.1/v1",
            "https://[2001:db8::1]/v1",
            "https://api.example.invalid:443/v1",
            "https://api.example.invalid:08443/v1",
            "https://api.example.invalid:0/v1",
            "https://api.example.invalid:65536/v1",
            "https://api.example.invalid",
            "https://@api.example.invalid/v1",
            "https://api.example.invalid/%76%31",
            "https://api.example.invalid/v1?",
            "https://api.example.invalid/v1#",
            "https://api.example.invalid/./v1",
            "https://api.example.invalid/api/../v1",
            "https://api.example.invalid/api//v1",
            "https://api.example.invalid/api\\v1",
            "https://api.example.invalid/v1\n",
            "https://api.example.invalid/é",
        ] {
            let route = Route {
                base: base.into(),
                ..route()
            };
            assert!(!route.valid(), "{base:?}");
            assert!(!route.allows(&Request { base, ..request() }), "{base:?}");
        }
    }

    #[test]
    fn rejects_invalid_identifiers_even_with_an_exact_match() {
        for name in [
            "",
            "two words",
            "line\nfeed",
            "non\u{a0}breaking",
            "del\u{7f}",
        ] {
            let bad_backend = Route {
                backend: name.into(),
                ..route()
            };
            assert!(!bad_backend.allows(&Request {
                backend: name,
                ..request()
            }));
            let bad_model = Route {
                models: vec![name.into()],
                ..route()
            };
            assert!(!bad_model.allows(&Request {
                model: name,
                ..request()
            }));
        }
        let empty = Route {
            models: vec![],
            ..route()
        };
        assert!(!empty.valid());
        let mut duplicate = route();
        duplicate.models.push("example/model".into());
        assert!(!duplicate.allows(&request()));
    }

    #[test]
    fn persisted_route_rejects_unknown_fields_and_egress() {
        let route = route();
        let mut value = serde_json::to_value(&route).unwrap();
        assert!(serde_json::from_value::<Route>(value.clone()).unwrap() == route);
        value["egress"] = serde_json::json!("proxy");
        assert!(serde_json::from_value::<Route>(value.clone()).is_err());
        value["egress"] = serde_json::json!("direct");
        value["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Route>(value).is_err());
    }
}
