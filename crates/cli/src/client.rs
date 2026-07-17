//! HTTP implementation of the [`Transport`] trait, using the synchronous `ureq`
//! client. This is the only place that knows about HTTP; the engine depends only
//! on the trait (design decision Q9).

use fsync_core::chunk::ChunkerParams;
use fsync_core::{Digest, DeviceId, RepoId};
use proto::{wire, CasOutcome, ChangeEntry, Session, Transport, TransportError};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// A blocking HTTP transport to an fsync server.
pub struct HttpClient {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl HttpClient {
    /// Create a client for `base_url` (e.g. `http://127.0.0.1:8080`).
    pub fn new(base_url: &str) -> Self {
        HttpClient {
            base: base_url.trim_end_matches('/').to_string(),
            token: None,
            agent: ureq::agent(),
        }
    }

    /// Set a previously-obtained bearer token (e.g. from stored config).
    pub fn with_token(mut self, token: String) -> Self {
        self.token = Some(token);
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token.as_deref().unwrap_or(""))
    }

    fn post_json<Req: Serialize, Res: DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
        auth: bool,
    ) -> Result<Res, TransportError> {
        let mut req = self.agent.post(&self.url(path));
        if auth {
            req = req.set("Authorization", &self.bearer());
        }
        parse_json(req.send_json(body))
    }

    fn get_json<Res: DeserializeOwned>(&self, path: &str) -> Result<Res, TransportError> {
        let req = self.agent.get(&self.url(path)).set("Authorization", &self.bearer());
        parse_json(req.call())
    }
}

fn parse_json<Res: DeserializeOwned>(
    result: Result<ureq::Response, ureq::Error>,
) -> Result<Res, TransportError> {
    match result {
        Ok(resp) => resp.into_json::<Res>().map_err(|e| TransportError::Protocol(e.to_string())),
        Err(ureq::Error::Status(code, resp)) => {
            let message = resp.into_string().unwrap_or_default();
            if code == 401 {
                Err(TransportError::Unauthorized(message))
            } else {
                Err(TransportError::Server { status: code, message })
            }
        }
        Err(ureq::Error::Transport(t)) => Err(TransportError::Io(t.to_string())),
    }
}

impl Transport for HttpClient {
    fn login(&mut self, username: &str, password: &str) -> Result<Session, TransportError> {
        let req = wire::LoginReq { username: username.to_string(), password: password.to_string() };
        let resp: wire::LoginResp = self.post_json("/v1/login", &req, false)?;
        self.token = Some(resp.token.clone());
        let device_id = DeviceId::from_hex(&resp.device_id)
            .map_err(|e| TransportError::Protocol(format!("bad device id: {e}")))?;
        Ok(Session { token: resp.token, device_id })
    }

    fn create_repo(&self, name: &str, params: ChunkerParams) -> Result<RepoId, TransportError> {
        let req = wire::CreateRepoReq {
            name: name.to_string(),
            min_size: params.min_size,
            avg_size: params.avg_size,
            max_size: params.max_size,
        };
        let resp: wire::CreateRepoResp = self.post_json("/v1/repos", &req, true)?;
        RepoId::from_hex(&resp.repo_id)
            .map_err(|e| TransportError::Protocol(format!("bad repo id: {e}")))
    }

    fn get_head(&self, repo: RepoId) -> Result<Option<Digest>, TransportError> {
        let resp: wire::HeadResp = self.get_json(&format!("/v1/repos/{}/head", repo.to_hex()))?;
        parse_opt_digest(resp.head)
    }

    fn cas_head(
        &self,
        repo: RepoId,
        parent: Option<Digest>,
        new: Digest,
    ) -> Result<CasOutcome, TransportError> {
        let req = wire::CasReq { parent: parent.map(|d| d.to_hex()), new: new.to_hex() };
        let resp: wire::CasResp =
            self.post_json(&format!("/v1/repos/{}/head", repo.to_hex()), &req, true)?;
        if resp.accepted {
            Ok(CasOutcome::Accepted)
        } else {
            Ok(CasOutcome::Rejected { current: parse_opt_digest(resp.head)? })
        }
    }

    fn missing(&self, repo: RepoId, have: &[Digest]) -> Result<Vec<Digest>, TransportError> {
        let req = wire::MissingReq { have: have.iter().map(|d| d.to_hex()).collect() };
        let resp: wire::MissingResp =
            self.post_json(&format!("/v1/repos/{}/missing", repo.to_hex()), &req, true)?;
        resp.missing
            .iter()
            .map(|h| Digest::from_hex(h).map_err(|e| TransportError::Protocol(e.to_string())))
            .collect()
    }

    fn put_object(&self, repo: RepoId, id: Digest, bytes: &[u8]) -> Result<(), TransportError> {
        let url = self.url(&format!("/v1/repos/{}/objects/{}", repo.to_hex(), id.to_hex()));
        let req = self.agent.put(&url).set("Authorization", &self.bearer());
        match req.send_bytes(bytes) {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, resp)) => Err(TransportError::Server {
                status: code,
                message: resp.into_string().unwrap_or_default(),
            }),
            Err(ureq::Error::Transport(t)) => Err(TransportError::Io(t.to_string())),
        }
    }

    fn get_object(&self, repo: RepoId, id: Digest) -> Result<Vec<u8>, TransportError> {
        let url = self.url(&format!("/v1/repos/{}/objects/{}", repo.to_hex(), id.to_hex()));
        let req = self.agent.get(&url).set("Authorization", &self.bearer());
        match req.call() {
            Ok(resp) => {
                let mut buf = Vec::new();
                use std::io::Read;
                resp.into_reader()
                    .read_to_end(&mut buf)
                    .map_err(|e| TransportError::Io(e.to_string()))?;
                Ok(buf)
            }
            Err(ureq::Error::Status(code, resp)) => Err(TransportError::Server {
                status: code,
                message: resp.into_string().unwrap_or_default(),
            }),
            Err(ureq::Error::Transport(t)) => Err(TransportError::Io(t.to_string())),
        }
    }

    fn changes(&self, repo: RepoId, cursor: u64) -> Result<Vec<ChangeEntry>, TransportError> {
        let resp: wire::ChangesResp =
            self.get_json(&format!("/v1/repos/{}/changes?cursor={}", repo.to_hex(), cursor))?;
        resp.entries
            .iter()
            .map(|e| {
                Ok(ChangeEntry {
                    seq: e.seq,
                    snapshot: Digest::from_hex(&e.snapshot)
                        .map_err(|err| TransportError::Protocol(err.to_string()))?,
                })
            })
            .collect()
    }
}

fn parse_opt_digest(v: Option<String>) -> Result<Option<Digest>, TransportError> {
    match v {
        Some(h) => Ok(Some(
            Digest::from_hex(&h).map_err(|e| TransportError::Protocol(e.to_string()))?,
        )),
        None => Ok(None),
    }
}
