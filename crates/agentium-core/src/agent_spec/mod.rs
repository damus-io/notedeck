//! `AgentSpec`: one agentic loop, set up per job.
//!
//! Notedeck runs one native agent loop. How much an agent can do is answered
//! by the spec it runs under, not by building a different agent for each job:
//! which model, which prompt, which toolsets, where each toolset's tools run,
//! what the policy loosens or tightens, and how far it may go before it stops.
//!
//! ```text
//! AgentSpec { slug, name, model, prompt, toolsets, policy, trust, budget, triggers }
//!               │                     │          │
//!               │      Toolset ── Runner ── Containment ─┐
//!               │      ToolSpec ── Capability ───────────┤
//!               │                                 base_approval (the table)
//!               └──────────────────────────────── Policy (widen, tighten)
//!                                                        ▼
//!                                                     Approval
//! ```
//!
//! ## A spec is local config, not wire format
//!
//! A spec never travels in a session event. `BackendType` is serialized into
//! kind-31988 tags, so a spec is **not** a new variant of it; a session run
//! under a spec carries two separate optional tags instead,
//! [`SPEC_TAG`] and [`CONTAINMENT_TAG`], which an old reader ignores. Specs
//! are read from JSON ([`AgentSpec::from_json`]). They are kept apart from
//! backend profiles (`config::BackendProfile`, kind 31992): a profile is an
//! env overlay for an external harness whose loop and tools we don't own,
//! while a spec configures our own loop. What the two share is a credential,
//! and a spec only names one ([`ModelRef::provider`]), never holds it.
//!
//! What does travel is a session's changes to its spec: its model (the
//! session's `model` tag) and its prompt and budget ([`SpecOverrides`],
//! `spec-*` tags), set at spawn for that session alone and applied over the
//! host's spec when its turns run ([`overrides`]).
//!
//! ## Private data and egress never share a context
//!
//! An agent that can read private boards and also fetch arbitrary URLs is an
//! exfiltration path: an injected page tells it to put board contents in the
//! next URL. [`AgentSpec::validate`] refuses a spec where one toolset reaches
//! the network and another holds private data. Web tools reach it, and so
//! does a coding toolset's shell on any runner, unless the spec's policy
//! makes the shell impossible ([`coding::network_tools`]). Research runs as
//! a [`Toolset::SubAgent`]: another spec, with no private data, that returns
//! a summary.
//!
//! A toolset's own data beside its own network is accepted: a coder reads
//! its repository and runs a shell that can reach the network, at full
//! power on the host, the same as Claude Code. What the rule stops is a
//! second toolset's data (private boards) put within reach of that shell.
//!
//! ### Unless the spec says it runs with the user's trust
//!
//! On the host the rule protects nothing a shell can't already undo. Bash
//! there runs as the user: it can run `nd headway show` and `curl`, so a
//! host coder without the Notedeck toolset still reaches the private boards,
//! just the long way round, exactly as a Claude Code session in Dave does.
//! Refusing the pair only makes a coder that wants notedeck's tools shell
//! out for them. So a spec may opt out, visibly: [`Trust::Host`]
//! (`"trust": "host"`) lets its host shell sit beside private data. It is
//! accepted only when the spec's tools run on the host
//! ([`Containment::Host`]); in a guest the rule is what keeps the guest's
//! network away from the boards, so a sandboxed spec can't set it. It
//! never lets a Web toolset in beside private data: an in-process fetch is
//! not a shell the user already gave the agent. The built-in that sets it
//! is `dave-code`, the user's own coder. The butler, the researcher and an
//! untrusted spawn don't, and keep the rule.

pub mod builtin;
pub mod catalog;
pub mod coding;
pub mod local_executor;
pub mod overrides;
pub mod policy;
pub mod pricing;
pub mod provider;
pub mod record;
#[cfg(test)]
mod tests;
pub mod trigger;
pub mod web;

use serde::{Deserialize, Serialize};

use crate::config::validate_slug;
use crate::tool::{Capability, ToolSpec};
pub use catalog::{Catalog, CatalogError, CatalogTool, ToolSource};
pub use overrides::SpecOverrides;
pub use policy::{
    base_approval, Approval, Containment, Policy, PolicyError, SessionMode, Tighten, Widen,
};
pub use trigger::{Trigger, TriggerError, TriggerSession};

/// The kind-31988 tag naming the spec a session runs under: `["agent-spec",
/// <slug>]`. Separate from the `backend` tag, so an old reader still sees the
/// backend and simply doesn't know the spec.
pub const SPEC_TAG: &str = "agent-spec";

/// The kind-31988 tag naming where the session's tools run:
/// `["containment", <Containment::as_str>]`.
pub const CONTAINMENT_TAG: &str = "containment";

/// One job's agent: the model, the prompt, the tools, where they run, what
/// they may do unasked, and how far it may go.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    /// Stable name, e.g. `butler`; the value of a session's [`SPEC_TAG`].
    pub slug: String,
    /// What a person calls it, e.g. "Dave Code", where the slug would read
    /// as an id (the new-session picker). `None` shows the slug
    /// ([`display_name`](Self::display_name)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The model and the provider that serves it.
    pub model: ModelRef,
    /// The system prompt: the agent's role.
    pub prompt: String,
    /// The tools it may call, grouped by where they come from.
    pub toolsets: Vec<Toolset>,
    /// Adjustments to the approval table.
    #[serde(default)]
    pub policy: Policy,
    /// An explicit widening of the private-data rule, for a spec that runs
    /// with the user's own trust (see the module docs). `None` keeps the
    /// rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    /// When the loop stops on its own.
    pub budget: Budget,
    /// When a session starts under the spec unasked (see [`trigger`]).
    /// Empty for a spec that only runs when someone starts it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<Trigger>,
}

/// What a spec's [`trust`](AgentSpec::trust) opts it into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Its host shell may sit beside private data: a coder on the host with
    /// the user's full privilege, as Claude Code is. Only for a spec whose
    /// tools run on the host ([`Containment::Host`]).
    Host,
}

/// The [`Toolset::Notedeck`] app that stands for every app the host offers
/// tools from: `"apps": ["*"]`. It stands alone in the list.
pub const ALL_APPS: &str = "*";

/// The model a spec runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    /// The provider's slug: an OpenAI backend profile of the account's, or a
    /// built-in (`openai`, `anthropic`, `ollama`), either of which holds the
    /// endpoint and the credential. A spec never carries a secret;
    /// [`provider::resolve`] finds them.
    pub provider: String,
    /// The model id the provider knows it by.
    pub model: String,
}

/// A group of tools a spec may call, and where they run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Toolset {
    /// Notedeck's own app tools (headway, notebook), run in-process over the
    /// user's nostr data.
    Notedeck {
        /// Which apps' tools, e.g. `["headway", "notebook"]`; never empty.
        /// An app is named as the host's tool registry files its tools
        /// (`chrome` for the shell's own; see the
        /// [catalog](catalog#the-notedeck-toolset-is-the-apps-registered-tools)).
        /// `["*"]` ([`ALL_APPS`]) is every app's on the host the session
        /// runs on, the shell's included.
        apps: Vec<String>,
    },
    /// Web search and fetch, in-process.
    Web,
    /// File and shell tools over a working tree, run by `runner`.
    Coding {
        /// Where the tools execute.
        runner: Runner,
    },
    /// Another spec, called as a tool: a question in, its summary out. The
    /// child keeps its own tools and budget; the parent sees only the
    /// answer.
    SubAgent {
        /// The child spec's slug.
        spec: String,
    },
}

/// What a [`Toolset`] is, without its settings: for duplicate checks and
/// error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolsetKind {
    Notedeck,
    Web,
    Coding,
    SubAgent,
}

/// Where a [`Toolset::Coding`] toolset's tools execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Runner {
    /// The tools run on the host, in notedeck's own process with Bash as
    /// a child ([`local_executor`]): no VM, and the user's full privilege.
    LocalExecutor,
    /// The tool executor in a microVM guest.
    Microsandbox {
        /// Whether the guest may write the repository's `.git`.
        git: SandboxGit,
    },
}

/// What a sandboxed guest may do to the repository's `.git`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxGit {
    /// Mounted read-only: commits, branches and rebases fail in the kernel.
    ReadOnly,
    /// Mounted read-write: the agent can commit.
    ReadWrite,
}

impl Runner {
    /// The table column this runner puts its tools in.
    pub fn containment(self) -> Containment {
        match self {
            Self::LocalExecutor => Containment::Host,
            Self::Microsandbox {
                git: SandboxGit::ReadOnly,
            } => Containment::SandboxedReview,
            Self::Microsandbox {
                git: SandboxGit::ReadWrite,
            } => Containment::SandboxedCommit,
        }
    }
}

impl Toolset {
    /// What kind of toolset this is.
    pub fn kind(&self) -> ToolsetKind {
        match self {
            Self::Notedeck { .. } => ToolsetKind::Notedeck,
            Self::Web => ToolsetKind::Web,
            Self::Coding { .. } => ToolsetKind::Coding,
            Self::SubAgent { .. } => ToolsetKind::SubAgent,
        }
    }

    /// The table column this toolset's tools run in. Only a coding toolset
    /// has a runner; the rest run inside notedeck.
    pub fn containment(&self) -> Containment {
        match self {
            Self::Coding { runner } => runner.containment(),
            Self::Notedeck { .. } | Self::Web | Self::SubAgent { .. } => Containment::InProcess,
        }
    }

    /// Whether its tools read data the user hasn't published: private
    /// boards and notebooks, a private repository.
    pub fn holds_private_data(&self) -> bool {
        match self {
            Self::Notedeck { .. } | Self::Coding { .. } => true,
            Self::Web | Self::SubAgent { .. } => false,
        }
    }

    /// Whether its tools can reach the network outside notedeck, before any
    /// policy: the web tools, and a coding toolset's shell on any runner. A
    /// sub-agent call doesn't: its child does, in a context with none of the
    /// parent's data. [`AgentSpec::reaches_network`] says whether a spec's
    /// policy closes it.
    pub fn has_egress(&self) -> bool {
        matches!(self, Self::Web | Self::Coding { .. })
    }
}

/// When the loop stops on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Most tool-call steps in one run; at least 1.
    pub max_steps: u32,
    /// Most spend in one run, in US cents, priced from the usage each
    /// response reports ([`pricing`]). A run on a model the price table
    /// doesn't list is never stopped for cost. A sub-agent's spend counts
    /// toward its parent's run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_cents: Option<u32>,
    /// Wall-clock limit for one run, in seconds, from its first request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl Budget {
    /// The step cap a loop runs under when no spec gives one: room for a
    /// real search-and-read task, and a stop for a model that keeps calling
    /// tools without ever answering.
    pub const DEFAULT_MAX_STEPS: u32 = 25;
}

/// Why an [`AgentSpec`] can't be used.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    /// The JSON doesn't parse as a spec.
    #[error("agent spec doesn't parse: {0}")]
    Parse(#[from] serde_json::Error),
    /// The slug isn't a valid name.
    #[error("invalid agent spec slug {0:?}: use 1-63 of a-z, 0-9 and -, not starting with -")]
    Slug(String),
    /// `model.provider` or `model.model` is empty.
    #[error("agent spec {0} names no model or provider")]
    Model(String),
    /// The spec has no tools at all.
    #[error("agent spec {0} has no toolsets")]
    NoToolsets(String),
    /// A toolset kind appears twice.
    #[error("agent spec {spec} lists the {kind:?} toolset twice")]
    DuplicateToolset { spec: String, kind: ToolsetKind },
    /// A Notedeck toolset names no apps.
    #[error("agent spec {0}: a notedeck toolset names its apps")]
    NoApps(String),
    /// A Notedeck toolset names [`ALL_APPS`] beside other apps.
    #[error("agent spec {0}: a notedeck toolset's \"*\" (every app) stands alone")]
    AllAppsNotAlone(String),
    /// A sub-agent toolset calls the spec itself.
    #[error("agent spec {0} calls itself as a sub-agent")]
    SelfSubAgent(String),
    /// Private data and web egress in one context.
    #[error(
        "agent spec {0} reads private data and reaches the network in one context: \
         move the web toolset into a sub-agent spec"
    )]
    PrivateDataWithEgress(String),
    /// Another toolset's private data beside a coding shell that can reach
    /// the network.
    #[error(
        "agent spec {0} reads private data beside a shell that can reach the network: \
         tighten Bash (or the shell class) to impossible, or drop the private toolset"
    )]
    PrivateDataWithShell(String),
    /// `trust: host` on a spec whose tools don't run on the host.
    #[error(
        "agent spec {spec}: trust \"host\" is for a coder on the host, \
         but its tools run {}", .containment.as_str()
    )]
    TrustOffHost {
        spec: String,
        containment: Containment,
    },
    /// `budget.max_steps` is zero.
    #[error("agent spec {0} has a zero step budget")]
    ZeroSteps(String),
    /// A spec called as a sub-agent holds private data, so the question's
    /// answer could carry it out (see [`AgentSpec::check_sub_agent`]).
    #[error("agent spec {0} can't be a sub-agent: it reads private data")]
    SubAgentHoldsPrivateData(String),
    /// A spec called as a sub-agent calls one of its own.
    #[error("agent spec {0} can't be a sub-agent: it calls a sub-agent of its own")]
    NestedSubAgent(String),
    /// A trigger can't run.
    #[error("agent spec {spec}: {source}")]
    Trigger {
        spec: String,
        #[source]
        source: TriggerError,
    },
    /// A trigger that can't fire on an event anyone could have caused: it
    /// names no senders, and the spec reads private data
    /// ([`AgentSpec::check_open_trigger`]).
    #[error(
        "agent spec {spec}: its trigger on {on}, which anyone can cause, names no \
         senders (\"from\") and the spec reads private data, so it fires only on the \
         owner's events: list the senders it answers, or drop the private toolsets"
    )]
    OpenTrigger { spec: String, on: String },
    /// The policy is malformed.
    #[error("agent spec {spec}: {source}")]
    Policy {
        spec: String,
        #[source]
        source: PolicyError,
    },
}

impl AgentSpec {
    /// Parse a spec from JSON and [`validate`](Self::validate) it. Unknown
    /// fields are an error, so a misspelled `tighten` never silently drops a
    /// restriction.
    pub fn from_json(json: &str) -> Result<Self, SpecError> {
        let spec: Self = serde_json::from_str(json)?;
        spec.validate()?;
        Ok(spec)
    }

    /// Check the spec can run: a valid slug, a model, at least one toolset
    /// and none twice, apps named, no self-call, never one toolset's
    /// private data beside another's egress (bar a host shell under
    /// [`Trust::Host`], which only a host spec may set), a non-zero step
    /// budget, and a well-formed policy.
    pub fn validate(&self) -> Result<(), SpecError> {
        let name = || self.slug.clone();
        validate_slug(&self.slug).map_err(|_| SpecError::Slug(name()))?;
        if self.model.provider.trim().is_empty() || self.model.model.trim().is_empty() {
            return Err(SpecError::Model(name()));
        }
        if self.toolsets.is_empty() {
            return Err(SpecError::NoToolsets(name()));
        }
        for (i, toolset) in self.toolsets.iter().enumerate() {
            let kind = toolset.kind();
            if self.toolsets[..i].iter().any(|t| t.kind() == kind) {
                return Err(SpecError::DuplicateToolset { spec: name(), kind });
            }
            match toolset {
                Toolset::Notedeck { apps } if apps.is_empty() => {
                    return Err(SpecError::NoApps(name()))
                }
                Toolset::Notedeck { apps }
                    if apps.len() > 1 && apps.iter().any(|a| a == ALL_APPS) =>
                {
                    return Err(SpecError::AllAppsNotAlone(name()))
                }
                Toolset::SubAgent { spec } if *spec == self.slug => {
                    return Err(SpecError::SelfSubAgent(name()))
                }
                _ => {}
            }
        }
        if self.trust == Some(Trust::Host) && self.containment() != Containment::Host {
            return Err(SpecError::TrustOffHost {
                spec: name(),
                containment: self.containment(),
            });
        }
        for (i, egress) in self.toolsets.iter().enumerate() {
            if !self.reaches_network(egress) {
                continue;
            }
            if self.trusts_host_shell(egress) {
                continue;
            }
            let others_private = self
                .toolsets
                .iter()
                .enumerate()
                .any(|(j, t)| j != i && t.holds_private_data());
            if !others_private {
                continue;
            }
            return Err(match egress {
                Toolset::Coding { .. } => SpecError::PrivateDataWithShell(name()),
                _ => SpecError::PrivateDataWithEgress(name()),
            });
        }
        if self.budget.max_steps == 0 {
            return Err(SpecError::ZeroSteps(name()));
        }
        for trigger in &self.triggers {
            trigger.validate().map_err(|source| SpecError::Trigger {
                spec: name(),
                source,
            })?;
        }
        self.policy.validate().map_err(|source| SpecError::Policy {
            spec: name(),
            source,
        })
    }

    /// Whether `toolset` is a host shell this spec's [`Trust::Host`] lets sit
    /// beside private data: its Coding toolset on the host runner. Never a
    /// Web toolset, and never a guest.
    fn trusts_host_shell(&self, toolset: &Toolset) -> bool {
        self.trust == Some(Trust::Host)
            && matches!(
                toolset,
                Toolset::Coding {
                    runner: Runner::LocalExecutor
                }
            )
    }

    /// Check `trigger`, one of this spec's, may fire on an event anyone
    /// could have caused (a DM, a mention): it names its senders
    /// ([`Trigger::from`]), or the spec holds no private data, so a stranger
    /// who reaches it reaches nothing of the user's. The dispatcher asks
    /// only for a source whose cause is anyone's; an owner's source fires
    /// any trigger.
    ///
    /// "Holds no private data" also means "runs no shell": every
    /// [`Toolset::Coding`] holds private data, so a spec that passes has
    /// web, sub-agent and nothing else. Its tools then act as nobody, since
    /// the tools that act as the user are notedeck's, which hold private
    /// data too, so no widening in its policy lets an event post as the
    /// user. A spec with a sender list keeps all of its power for those
    /// senders: the list is the owner saying they trust them.
    ///
    /// [`Trigger::from`]: trigger::Trigger::from
    pub fn check_open_trigger(&self, trigger: &Trigger) -> Result<(), SpecError> {
        if trigger.from.is_some() {
            return Ok(());
        }
        if !self.toolsets.iter().any(Toolset::holds_private_data) {
            return Ok(());
        }
        Err(SpecError::OpenTrigger {
            spec: self.slug.clone(),
            on: trigger.source.clone(),
        })
    }

    /// What the new-session picker calls it: its [`name`](Self::name), else
    /// its slug.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.slug)
    }

    /// Whether `toolset`'s tools reach the network under this spec's policy:
    /// [`Toolset::has_egress`], except a coding toolset whose network tools
    /// ([`coding::network_tools`]) the policy makes impossible under its
    /// runner's containment, by name or by class.
    pub fn reaches_network(&self, toolset: &Toolset) -> bool {
        if !matches!(toolset, Toolset::Coding { .. }) {
            return toolset.has_egress();
        }
        coding::network_tools().any(|tool| self.approval(toolset, &tool) != Approval::Impossible)
    }

    /// Check this spec can be called as another's sub-agent: it holds no
    /// private data, since whatever it reads goes back to the parent and
    /// whatever its context holds an injected page could send out, and it
    /// calls no sub-agent itself, so isolation is one level deep and easy
    /// to see.
    pub fn check_sub_agent(&self) -> Result<(), SpecError> {
        if self.toolsets.iter().any(Toolset::holds_private_data) {
            return Err(SpecError::SubAgentHoldsPrivateData(self.slug.clone()));
        }
        if self
            .toolsets
            .iter()
            .any(|t| t.kind() == ToolsetKind::SubAgent)
        {
            return Err(SpecError::NestedSubAgent(self.slug.clone()));
        }
        Ok(())
    }

    /// What happens when this spec's agent calls `tool` from `toolset`: the
    /// table's cell for the tool's class under the toolset's containment,
    /// adjusted by the spec's policy.
    pub fn approval(&self, toolset: &Toolset, tool: &ToolSpec) -> Approval {
        self.approval_for(tool.name(), tool.capability_class(), toolset.containment())
    }

    /// [`approval`](Self::approval) from the parts, for a tool known only by
    /// name and class (a sub-agent call, a tool from another process).
    pub fn approval_for(
        &self,
        tool: &str,
        class: Capability,
        containment: Containment,
    ) -> Approval {
        self.policy.resolve(tool, class, containment)
    }

    /// Where this spec's tools run, for the session's [`CONTAINMENT_TAG`]:
    /// its coding toolset's, else in-process.
    pub fn containment(&self) -> Containment {
        self.toolsets
            .iter()
            .find_map(|t| match t {
                Toolset::Coding { runner } => Some(runner.containment()),
                _ => None,
            })
            .unwrap_or(Containment::InProcess)
    }

    /// The session tags naming this spec and its containment.
    pub fn session_tags(&self) -> SessionSpecTags<'_> {
        SessionSpecTags {
            spec: &self.slug,
            containment: self.containment(),
        }
    }
}

/// The values a session run under a spec carries, beside (never in) its
/// `backend` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSpecTags<'a> {
    /// The [`SPEC_TAG`] value.
    pub spec: &'a str,
    /// The [`CONTAINMENT_TAG`] value, via [`Containment::as_str`].
    pub containment: Containment,
}
