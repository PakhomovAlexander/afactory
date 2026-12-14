//! GitHub publication adapter. A host supplies scoped credentials and transport.

use super::*;
use serde_json::{Value, json};

/// All endpoints are relative to the machine-admitted GitHub API origin.
/// Transport failures after a send must return `AmbiguousEffect`.
pub trait GitHubIo {
    fn get(&mut self, endpoint: &str) -> Result<Value>;
    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value>;

    /// Check authority after preparing the write and immediately before sending it.
    fn post_mutation(
        &mut self,
        endpoint: &str,
        body: &Value,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<Value> {
        authorize_send()?;
        self.post(endpoint, body)
    }

    fn publisher_login(&mut self) -> Result<String>;

    /// The independently admitted, dedicated actor for this repository's merge effects.
    fn merge_actor(&mut self) -> Result<String> {
        Err(Error::UnsupportedAtomicBaseCas)
    }

    /// The authenticated issue author and complete edit history, as observed
    /// by the host issue reader. An unavailable history must fail closed.
    fn issue_actors(&mut self, repository: &str, issue: i64) -> Result<BTreeSet<String>>;

    /// Send a leased Git push to the named repository only. The remote must
    /// compare the expected old object with zero before creating the ref.
    fn push_create(
        &mut self,
        subject: &Subject,
        full_ref: &str,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()>;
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
        let open = match field("/state")? {
            "open" => true,
            "closed" => false,
            _ => return Err(Error::AmbiguousEffect),
        };
        Ok(PullRequest {
            number,
            subject: Subject {
                repository: self.repository.to_owned(),
                base_branch: field("/base/ref")?.into(),
                base_sha: field("/base/sha")?.into(),
                head_sha: field("/head/sha")?.into(),
            },
            author_login: field("/user/login")?.into(),
            contributor_logins: BTreeSet::new(),
            head_ref: format!("refs/heads/{}", field("/head/ref")?),
            body: field("/body")?.into(),
            open,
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

    fn read_pr(&mut self, number: i64) -> Result<Value> {
        if number <= 0 {
            return Err(Error::WrongPullRequest);
        }
        let value = self
            .io
            .get(&format!("repos/{}/pulls/{number}", self.repository))?;
        if value["number"].as_i64() != Some(number) {
            return Err(Error::WrongPullRequest);
        }
        Ok(value)
    }

    fn graph(&mut self, query: &str, variables: Value) -> Result<Value> {
        let response = self
            .io
            .post("graphql", &json!({"query": query, "variables": variables}))?;
        Self::graph_data(response)
    }

    fn graph_data(response: Value) -> Result<Value> {
        match response.get("errors") {
            None => {}
            Some(Value::Array(errors)) if errors.is_empty() => {}
            Some(Value::Array(errors))
                if (response["data"].is_null()
                    || response.pointer("/data/updateRefs") == Some(&Value::Null))
                    && !errors.is_empty()
                    && errors.iter().all(|error| {
                        matches!(error["type"].as_str(), Some("FORBIDDEN"))
                            || error.pointer("/extensions/code").and_then(Value::as_str)
                                == Some("undefinedField")
                    }) =>
            {
                return Err(Error::UnsupportedAtomicBaseCas);
            }
            _ => return Err(Error::AmbiguousEffect),
        }
        response
            .get("data")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or(Error::AmbiguousEffect)
    }

    fn merge_view(&mut self, pr: &PullRequest) -> Result<Value> {
        let (owner, name) = self
            .repository
            .split_once('/')
            .ok_or(Error::WrongPullRequest)?;
        let data = self.graph(
            "query AfMergeView($owner:String!, $name:String!, $number:Int!) {
                repository(owner:$owner, name:$name) {
                    id nameWithOwner viewerPermission
                    pullRequest(number:$number) {
                        number baseRefName baseRefOid headRefName headRefOid
                        state isDraft mergeStateStatus
                        commits(first:100) {
                            totalCount pageInfo { hasNextPage }
                            nodes { commit {
                                oid committer { user { login } }
                                authors(first:100) {
                                    totalCount pageInfo { hasNextPage }
                                    nodes { user { login } }
                                }
                            } }
                        }
                    }
                }
            }",
            json!({"owner": owner, "name": name, "number": pr.number}),
        )?;
        let repo = &data["repository"];
        let observed = &repo["pullRequest"];
        if repo["nameWithOwner"] != self.repository
            || observed["number"].as_i64() != Some(pr.number)
            || observed["baseRefName"] != pr.subject.base_branch
            || observed["headRefName"].as_str() != pr.head_ref.strip_prefix("refs/heads/")
        {
            return Err(Error::WrongPullRequest);
        }
        if observed["baseRefOid"] != pr.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        if observed["headRefOid"] != pr.subject.head_sha {
            return Err(Error::HeadMoved);
        }
        Ok(repo.clone())
    }

    fn matching_pushes(&mut self, subject: &Subject, actor: &str) -> Result<usize> {
        let reference = format!("refs/heads/{}", subject.base_branch);
        let activity = self.io.get(&format!(
            "repos/{}/activity?ref={}&actor={}&activity_type=push&per_page=100",
            self.repository,
            encode(&reference),
            encode(actor),
        ))?;
        let entries = activity.as_array().ok_or(Error::AmbiguousEffect)?;
        Ok(entries
            .iter()
            .filter(|entry| {
                entry["ref"] == reference
                    && entry["before"] == subject.base_sha
                    && entry["after"] == subject.head_sha
                    && entry["push_type"] == "normal"
                    && entry.pointer("/pusher/login").and_then(Value::as_str) == Some(actor)
                    && entry["id"].as_u64().is_some_and(|id| id > 0)
            })
            .count())
    }

    fn merge_preflight(&mut self, pr: &PullRequest) -> Result<String> {
        self.scope(&pr.subject)?;
        let source = pr
            .head_ref
            .strip_prefix("refs/heads/")
            .ok_or(Error::WrongPullRequest)?;
        if !pr.open || source == pr.subject.base_branch || pr.subject.head_sha.len() != 40 {
            return Err(Error::UnsupportedAtomicBaseCas);
        }
        let actor = self.io.merge_actor()?;
        if self.base(&pr.subject)? != pr.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        if self.ref_oid(source)? != pr.subject.head_sha {
            return Err(Error::HeadMoved);
        }
        let response = self.read_pr(pr.number)?;
        let live = self.parse(&response)?;
        let mut expected = pr.clone();
        expected.contributor_logins.clear();
        if live != expected {
            return Err(Error::WrongPullRequest);
        }
        let repo = self.merge_view(pr)?;
        let view = &repo["pullRequest"];
        if repo["viewerPermission"] != "WRITE" {
            return Err(Error::UnsupportedAtomicBaseCas);
        }
        let rules = self.io.get(&format!(
            "repos/{}/rules/branches/{}",
            self.repository,
            encode(&pr.subject.base_branch),
        ))?;
        for rule in rules.as_array().ok_or(Error::UnsupportedAtomicBaseCas)? {
            match rule["type"].as_str() {
                None | Some("merge_queue" | "pull_request") => {
                    return Err(Error::UnsupportedAtomicBaseCas);
                }
                _ => {}
            }
        }
        if view["state"] != "OPEN"
            || view["isDraft"] != false
            || view["mergeStateStatus"] != "CLEAN"
        {
            return Err(Error::RequiredChecksUnmet);
        }
        if contributors(view, &pr.subject.head_sha)? != pr.contributor_logins {
            return Err(Error::WrongPullRequest);
        }

        if self.matching_pushes(&pr.subject, &actor)? != 0 {
            return Err(Error::AmbiguousEffect);
        }
        let comparison = self.io.get(&format!(
            "repos/{}/compare/{}...{}",
            self.repository, pr.subject.base_sha, pr.subject.head_sha,
        ))?;
        if comparison["status"] != "ahead"
            || comparison
                .pointer("/base_commit/sha")
                .and_then(Value::as_str)
                != Some(&pr.subject.base_sha)
            || comparison
                .pointer("/merge_base_commit/sha")
                .and_then(Value::as_str)
                != Some(&pr.subject.base_sha)
        {
            return Err(Error::Invalid("GitHub fast-forward evidence"));
        }
        repo["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or(Error::AmbiguousEffect)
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
        let value = self.read_pr(number)?;
        let mut pr = self.parse(&value)?;
        let view = self.merge_view(&pr)?;
        pr.contributor_logins = contributors(&view["pullRequest"], &pr.subject.head_sha)?;
        Ok(pr)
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
            Some([value]) => {
                let listed = self.parse(value)?;
                let detail = self.read_pr(listed.number)?;
                let observed = self.parse(&detail)?;
                if observed != listed {
                    return Err(Error::AmbiguousEffect);
                }
                if self.base(&target.subject)? != target.subject.base_sha {
                    return Err(Error::BaseMoved);
                }
                if self.ref_oid(branch)? != target.subject.head_sha {
                    return Err(Error::HeadMoved);
                }
                Ok(Some(observed))
            }
            _ => Err(Error::AmbiguousEffect),
        }
    }

    fn open(
        &mut self,
        target: &OpenMutation,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.scope(&target.subject)?;
        let branch = open_branch(target)?;
        if self.io.publisher_login()? != target.publisher_login {
            return Err(Error::Invalid("GitHub publisher identity"));
        }
        if self.base(&target.subject)? != target.subject.base_sha {
            return Err(Error::BaseMoved);
        }
        self.io
            .push_create(&target.subject, &target.head_ref, authorize_send)?;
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
        self.io.post_mutation(&endpoint, &body, authorize_send)?;
        Ok(())
    }

    fn check_merge(&mut self, pr: &PullRequest) -> Result<()> {
        self.merge_preflight(pr).map(|_| ())
    }

    fn merge_identity(&mut self) -> Result<Option<String>> {
        self.io.merge_actor().map(Some)
    }

    fn merge_cas(
        &mut self,
        target: &MergeMutation,
        authorize_send: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        if !af_contracts::is_digest(&target.idempotency_key) {
            return Err(Error::Invalid("GitHub effect identity"));
        }
        let pr = &target.pr;
        let repository_id = self.merge_preflight(pr)?;
        let subject = &pr.subject;
        let response = self.io.post_mutation(
            "graphql",
            &json!({
                "query": "mutation AfMerge($input:UpdateRefsInput!) {
                    updateRefs(input:$input) { clientMutationId }
                }",
                "variables": {"input": {
                    "repositoryId": repository_id,
                    "clientMutationId": target.idempotency_key,
                    "refUpdates": [
                        {"name": pr.head_ref, "beforeOid": subject.head_sha, "afterOid": subject.head_sha, "force": false},
                        {"name": format!("refs/heads/{}", subject.base_branch),
                         "beforeOid": subject.base_sha, "afterOid": subject.head_sha, "force": false}
                    ]
                }}
            }),
            authorize_send,
        )?;
        let data = Self::graph_data(response)?;
        if data
            .pointer("/updateRefs/clientMutationId")
            .and_then(Value::as_str)
            != Some(&target.idempotency_key)
        {
            return Err(Error::AmbiguousEffect);
        }
        Ok(())
    }

    fn find_merge(&mut self, target: &MergeMutation) -> Result<Option<MergeMutation>> {
        let pr = &target.pr;
        let subject = &pr.subject;
        self.scope(subject)?;
        let actor = self.io.merge_actor()?;
        let response = self
            .read_pr(pr.number)
            .map_err(|_| Error::AmbiguousEffect)?;
        let observed = self.parse(&response).map_err(|_| Error::AmbiguousEffect)?;
        if response["state"] != "closed"
            || observed.number != pr.number
            || observed.subject.repository != subject.repository
            || observed.subject.base_branch != subject.base_branch
            || observed.subject.head_sha != subject.head_sha
            || observed.author_login != pr.author_login
            || observed.head_ref != pr.head_ref
            || observed.body != pr.body
            || response["merged"] != true
            || response["merge_commit_sha"] != subject.head_sha
            || self.base(subject)? != subject.head_sha
        {
            return Ok(None);
        }

        // The exact authenticated branch transition must be attributable to the
        // dedicated publisher. A merged PR or reachability alone is insufficient.
        let matches = self.matching_pushes(subject, &actor)?;
        Ok((matches == 1).then(|| target.clone()))
    }
}

fn complete_nodes(connection: &Value) -> Result<&[Value]> {
    let nodes = connection["nodes"]
        .as_array()
        .ok_or(Error::AmbiguousEffect)?;
    if connection.pointer("/pageInfo/hasNextPage") != Some(&Value::Bool(false))
        || connection["totalCount"].as_u64() != Some(nodes.len() as u64)
        || nodes.is_empty()
    {
        return Err(Error::Invalid("incomplete GitHub contributors"));
    }
    Ok(nodes)
}

fn contributors(view: &Value, head: &str) -> Result<BTreeSet<String>> {
    let mut logins = BTreeSet::new();
    let mut includes_head = false;
    for node in complete_nodes(&view["commits"])? {
        let commit = &node["commit"];
        let oid = commit["oid"]
            .as_str()
            .filter(|oid| git::oid(oid))
            .ok_or(Error::AmbiguousEffect)?;
        includes_head |= oid == head;
        for person in
            std::iter::once(&commit["committer"]).chain(complete_nodes(&commit["authors"])?)
        {
            let login = person
                .pointer("/user/login")
                .and_then(Value::as_str)
                .filter(|login| !login.is_empty())
                .ok_or(Error::Invalid("unresolved GitHub contributor"))?;
            logins.insert(login.to_owned());
        }
    }
    if !includes_head {
        return Err(Error::HeadMoved);
    }
    Ok(logins)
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
