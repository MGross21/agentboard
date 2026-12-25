//! Checks the access tokens issued by the sign-in service.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;

const REFRESH_AT_MOST_EVERY: Duration = Duration::from_secs(60);
const CLOCK_SKEW_SECONDS: u64 = 10;
const ALGORITHMS: [Algorithm; 3] = [Algorithm::RS256, Algorithm::PS256, Algorithm::ES256];

/// A signed-in person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    /// Stable and unique at the sign-in service.
    pub id: String,
    /// For showing to people.
    pub name: String,
    pub groups: Vec<String>,
}

pub struct Gate {
    issuer: String,
    audience: String,
    keys_url: Url,
    keys: Mutex<Keys>,
}

struct Keys {
    by_id: HashMap<String, DecodingKey>,
    fetched: Instant,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: Url,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl Gate {
    /// Reads the sign-in service's published keys. `audience` is what tokens must be issued for.
    pub fn connect(issuer: &str, audience: &str) -> Result<Self> {
        let discovery =
            format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let found: Discovery = fetch(&Url::parse(&discovery)?)?;
        ensure!(found.issuer == issuer, "{discovery} describes {}, not {issuer}", found.issuer);
        let keys = Keys { by_id: fetch_keys(&found.jwks_uri)?, fetched: Instant::now() };
        Ok(Self {
            issuer: found.issuer,
            audience: audience.to_owned(),
            keys_url: found.jwks_uri,
            keys: Mutex::new(keys),
        })
    }

    /// May wait for the sign-in service when it has changed its keys.
    pub fn admit(&self, token: &str) -> Result<Person> {
        let header = decode_header(token)?;
        ensure!(ALGORITHMS.contains(&header.alg), "{:?} tokens are not accepted", header.alg);
        let key = self.key(&header.kid.context("token names no key")?)?;

        let mut rules = Validation::new(header.alg);
        rules.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        rules.set_issuer(&[&self.issuer]);
        rules.set_audience(&[&self.audience]);
        rules.validate_nbf = true;
        rules.leeway = CLOCK_SKEW_SECONDS;
        let Claims { sub, rest } = decode::<Claims>(token, &key, &rules)?.claims;

        ensure!(!sub.is_empty(), "token names nobody");
        let name = ["preferred_username", "email", "name"]
            .iter()
            .find_map(|claim| rest.get(*claim)?.as_str())
            .unwrap_or(&sub)
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        let groups = rest.get("groups").and_then(Value::as_array).into_iter().flatten();
        let groups = groups.filter_map(Value::as_str).map(str::to_owned).collect();
        Ok(Person { id: sub, name, groups })
    }

    fn key(&self, id: &str) -> Result<DecodingKey> {
        let mut keys = self.keys()?;
        if !keys.by_id.contains_key(id) && keys.fetched.elapsed() >= REFRESH_AT_MOST_EVERY {
            keys.fetched = Instant::now();
            drop(keys);
            let fresh = fetch_keys(&self.keys_url)?;
            keys = self.keys()?;
            keys.by_id = fresh;
        }
        keys.by_id.get(id).cloned().context("token is signed with an unknown key")
    }

    /// Never hold this while waiting for the sign-in service.
    fn keys(&self) -> Result<MutexGuard<'_, Keys>> {
        self.keys.lock().map_err(|_| anyhow!("key store is broken"))
    }
}

fn fetch_keys(url: &Url) -> Result<HashMap<String, DecodingKey>> {
    let set: JwkSet = fetch(url)?;
    let usable = set
        .keys
        .iter()
        .filter_map(|jwk| Some((jwk.common.key_id.clone()?, DecodingKey::from_jwk(jwk).ok()?)));
    let keys: HashMap<_, _> = usable.collect();
    ensure!(!keys.is_empty(), "{url} lists no usable keys");
    Ok(keys)
}

fn fetch<T: for<'de> Deserialize<'de>>(url: &Url) -> Result<T> {
    if url.scheme() != "https" && !is_loopback(url) {
        bail!("{url} must use https");
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .max_redirects(0)
        .build()
        .into();
    agent
        .get(url.as_str())
        .call()
        .and_then(|mut response| response.body_mut().read_json())
        .with_context(|| format!("cannot read {url}"))
}

pub fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    use super::*;

    /// Serves a key list once, then accepts connections and never answers.
    fn sign_in_service_that_hangs() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = format!(r#"{{"issuer":"{issuer}","jwks_uri":"{issuer}/keys"}}"#);
        let keys = r#"{"keys":[{"kty":"RSA","kid":"known","n":"AQAB","e":"AQAB"}]}"#.to_owned();
        thread::spawn(move || {
            for body in [discovery, keys] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let length = body.len();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                )
                .unwrap();
            }
            let _open: Vec<_> = listener.incoming().collect();
        });
        issuer
    }

    #[test]
    fn a_hanging_sign_in_service_does_not_block_known_keys() {
        let gate = Gate::connect(&sign_in_service_that_hangs(), "board").unwrap();
        gate.keys.lock().unwrap().fetched -= REFRESH_AT_MOST_EVERY;
        thread::scope(|scope| {
            scope.spawn(|| assert!(gate.key("unknown").is_err()));
            thread::sleep(Duration::from_millis(200));
            let (done, answered) = mpsc::channel();
            let gate = &gate;
            scope.spawn(move || done.send(gate.key("known").is_ok()));
            assert_eq!(answered.recv_timeout(Duration::from_secs(1)), Ok(true));
        });
    }
}
