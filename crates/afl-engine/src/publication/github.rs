//! GitHub REST open adapter. A host supplies scoped credentials and transport.

use super::*;
use serde_json::{Value, json};

/// All endpoints are relative to the machine-admitted GitHub API origin.
/// Transport failures after a send must return `AmbiguousEffect`.
pub trait GitHubIo {
    fn get(&mut self, endpoint: &str) -> Result<Value>;
    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value>;
    fn publisher_login(&mut self) -> Result<String>;

    /// The authenticated issue author and complete edit history, as observed
    /// by the host issue reader. An unavailable history must fail closed.
    fn issue_actors(&mut self, repository: &str, issue: i64) -> Result<BTreeSet<String>>;

    /// Send a leased Git push to the named repository only. The remote must
    /// compare the expected old object with zero before creating the ref.
    fn push_create(&mut self, subject: &Subject, full_ref: &str) -> Result<()>;
}

pub struct GitHub<'a, T> {
    repository: &'a str,
    io: &'a mut T,
}

impl<'a, T: GitHubIo> GitHub<'a, T> {
    pub fn new(repository: &'a str, io: &'a mut T) -> Self {
        Self { repository, io }
    }

    fn scope(&self, subject: &Subject) -> Result<()> {
        subject.check()?;
        if self.repository != subject.repository {
            return Err(Error::Invalid("GitHub repository admission"));
        }
        Ok(())
    }

    fn parse(&self, value: &Value) -> Result<PullRequest> {
        let field = |name: &str| {
            value
                .pointer(name)
                .and_then(Value::as_str)
                .ok_or(Error::AmbiguousEffect)
        };
        if field("/head/repo/full_name")? != self.repository
            || field("/base/repo/full_name")? != self.repository
        {
            return Err(Error::WrongPullRequest);
        }
        let number = value["number"]
            .as_i64()
            .filter(|number| *number > 0)
            .ok_or(Error::AmbiguousEffect)?;
        Ok(PullRequest {
            number,
            subject: Subject {
                repository: self.repository.to_owned(),
                base_branch: field("/base/ref")?.into(),
                base_sha: field("/base/sha")?.into(),
                head_sha: field("/head/sha")?.into(),
            },
            author_login: field("/user/login")?.into(),
            // This REST adapter supports opening and exact open lookup. It
            // refuses merge before using a PR contributor set.
            contributor_logins: BTreeSet::new(),
            head_ref: format!("refs/heads/{}", field("/head/ref")?),
            body: field("/body")?.into(),
            open: field("/state")? == "open",
        })
    }

    fn ref_oid(&mut self, branch: &str) -> Result<String> {
        let endpoint = format!("repos/{}/git/ref/heads/{}", self.repository, encode(branch));
        let response = self.io.get(&endpoint)?;
        let oid = response
            .pointer("/object/sha")
            .and_then(Value::as_str)
            .filter(|oid| git::oid(oid));
        if response["ref"] != format!("refs/heads/{branch}")
            || response.pointer("/object/type").and_then(Value::as_str) != Some("commit")
        {
            return Err(Error::AmbiguousEffect);
        }
        oid.map(str::to_owned).ok_or(Error::AmbiguousEffect)
    }
}

impl<T: GitHubIo> Remote for GitHub<'_, T> {
    fn base(&mut self, subject: &Subject) -> Result<String> {
        self.scope(subject)?;
        self.ref_oid(&subject.base_branch)
    }

    fn issue_actors(&mut self, repository: &str, issue: i64) -> Result<BTreeSet<String>> {
        if repository != self.repository || issue <= 0 {
            return Err(Error::Invalid("GitHub issue admission"));
        }
        self.io.issue_actors(repository, issue)
    }

    fn pull_request(&mut self, repository: &str, number: i64) -> Result<PullRequest> {
        if repository != self.repository || number <= 0 {
            return Err(Error::WrongPullRequest);
        }
        let value = self.io.get(&format!("repos/{repository}/pulls/{number}"))?;
        self.parse(&value)
    }

    fn find_open(&mut self, target: &OpenMutation) -> Result<Option<PullRequest>> {
        self.scope(&target.subject)?;
        let branch = open_branch(target)?;
        let (owner, _) = self
            .repository
            .split_once('/')
            .ok_or(Error::Invalid("GitHub repository"))?;
        let endpoint = format!(
            "repos/{}/pulls?state=all&head={}&base={}&per_page=2",
            self.repository,
            encode(&format!("{owner}:{branch}")),
            encode(&target.subject.base_branch)
        );
        let value = self.io.get(&endpoint)?;
        match value.as_array().map(Vec::as_slice) {
            Some([]) => Ok(None),
            Some([pr]) => Ok(Some(self.parse(pr)?)),
            _ => Err(Error::AmbiguousEffect),
        }
    }

    fn open(&mut self, target: &OpenMutation) -> Result<()> {
        self.scope(&target.subject)?;
        let branch = open_branch(target)?;
        if self.io.publisher_login()? != target.publisher_login {
            return Err(Error::Invalid("GitHub publisher identity"));
        }
        if self.base(&target.subject)? != target.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        self.io.push_create(&target.subject, &target.head_ref)?;
        if self.base(&target.subject)? != target.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        if self.ref_oid(branch)? != target.subject.head_sha {
            return Err(Error::HeadMoved);
        }
        let endpoint = format!("repos/{}/pulls", self.repository);
        let body = json!({
            "title": format!("Implement issue #{}", RunReport::from_body(&target.body)?.issue()),
            "body": target.body,
            "head": branch,
            "base": target.subject.base_branch,
        });
        self.io.post(&endpoint, &body)?;
        Ok(())
    }
}

fn open_branch(target: &OpenMutation) -> Result<&str> {
    if !af_contracts::is_digest(&target.idempotency_key) {
        return Err(Error::Invalid("GitHub effect identity"));
    }
    let branch = target
        .head_ref
        .strip_prefix("refs/heads/")
        .ok_or(Error::Invalid("GitHub head ref"))?;
    if branch != format!("af-publication/{}", &target.idempotency_key[7..]) {
        return Err(Error::Invalid("GitHub head ref"));
    }
    Ok(branch)
}

fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}
