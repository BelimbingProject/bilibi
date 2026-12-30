//! Release controls embedded in the Software page’s Releases tab and the
//! manual upload.
use crate::{web::PAGES, MANAGE, VIEW};
use askama::Template;
use bilibi_agent_api::Error as AgentError;
use bilibi_authz::authorize_operator;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_system_instance::Instance;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    flex_table::{Instant, InstantView},
    forms::{Field, InputKind},
    page::{LiveInput, LiveRequest, Uploads},
    ActionLink, Alert, BuiltinColumn, Button, ButtonVariant, Card, ColumnsOutcome, Fact, Facts,
    FlexRow, FlexTable, Fold, Form, Html, IconButton, ListColumns, SectionHeading, StatusKind,
    TableEmpty, UploadSpec,
};
use jiff::Timestamp;
use serde_json::{json, Value};

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<div data-hook="ClipboardCopy">{% call ui::copy_box(id=id, label="From a terminal on the server:", text=command, copy_label="Copy command") %}{% endcall %}</div>"#,
    ext = "html"
)]
pub(crate) struct TerminalCommand<'a> {
    pub id: &'a str,
    pub command: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<div data-hook="ClipboardCopy">{% call ui::copy_box(id=id, label=label, text=prompt, copy_label=copy_label) %}{% endcall %}</div>"#,
    ext = "html"
)]
pub(super) struct UpdatePrompt<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub copy_label: &'a str,
    pub prompt: &'a str,
}

pub const PATH: &str = "/system/software/releases";
/// The file input's name: the key the owner consumes by.
const UPLOAD: &str = "release_file";
/// An operator-signed release's detached DSSE proof.
const PROOF: &str = "release_proof";
const SERVER_FILES: &str = "server_files";
/// A release file is a compressed program: tens of megabytes, so the input
/// is resumable and a dropped connection carries on where it stopped.
const UPLOAD_BYTES: u64 = bilibi_ui::upload::MAX_FILE_SIZE;

fn render(template: impl Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}

/// Release-tab state: upload input, list columns, GitHub controls and feedback.
pub(super) struct ReleaseFiles {
    pages: crate::web::Pages,
    pub(super) uploads: Uploads,
    waiting: KeptColumns,
    github_columns: KeptColumns,
    /// Include GitHub files marked as a pre-release. Drafts stay hidden.
    github_prerelease: bool,
    /// The next render asks GitHub now, unless GitHub is limiting this server.
    github_refresh: bool,
    github_error: Option<String>,
    step_up_error: String,
    pub(super) flash: Option<(StatusKind, String)>,
}
fn github_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("tag", "Tag"),
        BuiltinColumn::new("target", "For"),
        BuiltinColumn::new("file", "File"),
        BuiltinColumn::new("asset", "GitHub asset"),
        BuiltinColumn::new("installed", "Installed"),
        BuiltinColumn::new("digest", "Archive SHA-256"),
        BuiltinColumn::new("published", "Published"),
    ]
}
fn waiting_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("bundle", "File"),
        BuiltinColumn::new("release", "Release").right(),
        BuiltinColumn::new("from", "Made on"),
        BuiltinColumn::new("platform", "Bilibi"),
        BuiltinColumn::new("domains", "Domains"),
        BuiltinColumn::new("checksum", "File checksum"),
    ]
}
impl ReleaseFiles {
    pub(super) fn new(pages: crate::web::Pages) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            uploads: Uploads::new([
                UploadSpec::resumable(UPLOAD, UPLOAD_BYTES).accept([
                    ".tar.gz",
                    ".tgz",
                    "application/gzip",
                    "application/x-gzip",
                ]),
                UploadSpec::new(PROOF, 64 * 1024).accept([".json", "application/json"]),
                UploadSpec::new(SERVER_FILES, UPLOAD_BYTES).max_entries(4),
            ]),
            // no table: files waiting on this server's disk
            waiting: KeptColumns::later(
                views.clone(),
                "base-software-waiting",
                ListColumns::mount("release-files-waiting", waiting_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            // no table: releases read from GitHub
            github_columns: KeptColumns::later(
                views.clone(),
                "base-software-github",
                ListColumns::mount("release-files-github", github_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            github_prerelease: false,
            github_refresh: false,
            github_error: None,
            step_up_error: String::new(),
            flash: None,
        })
    }
    fn say(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }
    async fn github_save(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        event: &'static str,
        input: Value,
        scope: &Scope,
        field_posted: bool,
    ) -> Result<()> {
        let call = bilibi_agent_api::page::Call {
            scope,
            credential: request.credential,
            service: PAGES,
            event,
            contract: "base.software.github",
        };
        self.github_error = None;
        match self
            .pages
            .contracts
            .submit(request.db, &call, input.clone())
            .await
        {
            Ok(_) => {
                self.github_refresh = true;
                let message = "GitHub settings saved.";
                self.say(StatusKind::Success, message);
            }
            Err(AgentError::InvalidInput(fields)) => {
                let message = fields
                    .values()
                    .flatten()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "The GitHub settings were not accepted.".into());
                self.github_error = Some(message.clone());
                self.say(StatusKind::Error, message);
            }
            Err(AgentError::Backend(Error::StepUpRequired { reason, .. })) => {
                self.step_up_error =
                    bilibi_step_up::inline_refusal(reason, field_posted).to_owned();
            }
            Err(AgentError::Backend(Error::Unauthorized)) => return Err(Error::Unauthorized),
            Err(AgentError::Forbidden) => {
                let message = bilibi_ui::forbidden_server_owner("change the GitHub repository");
                self.github_error = Some(message.clone());
                self.say(StatusKind::Error, message);
            }
            Err(AgentError::Backend(error)) => {
                let message = format!("The GitHub settings could not be saved ({error:?}).");
                self.github_error = Some(message.clone());
                self.say(StatusKind::Error, message);
            }
            Err(_) => {
                let message = "The GitHub settings could not be saved.";
                self.github_error = Some(message.into());
                self.say(StatusKind::Error, message);
            }
        }
        Ok(())
    }
    async fn upload(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let files = self.uploads.consume(UPLOAD);
        let Some(file) = files.into_iter().next() else {
            self.say(StatusKind::Info, "Choose a release file first.");
            return Ok(());
        };
        let proof = self
            .uploads
            .consume(PROOF)
            .into_iter()
            .next()
            .map(|file| (file.name, file.bytes));
        let server_files = self
            .uploads
            .consume(SERVER_FILES)
            .into_iter()
            .map(|file| (file.name, file.bytes))
            .collect();
        match self
            .pages
            .software
            .take_upload(db, scope, &file.name, file.bytes, proof, server_files)
            .await?
        {
            Ok(upload) => {
                let facts = &upload.facts;
                let from = facts["from"]["label"]
                    .as_str()
                    .map_or(String::new(), |label| format!(" from {label}"));
                let release = facts["release"]
                    .as_u64()
                    .map_or("a release".to_owned(), |n| format!("release {n}"));
                self.say(
                    StatusKind::Success,
                    format!(
                        "Received {release}{from} as {}. Choose it below to review and install it.",
                        upload.bundle
                    ),
                );
            }
            Err(why) => self.say(StatusKind::Error, why),
        }
        Ok(())
    }
    async fn discard(&mut self, db: &mut Db, scope: &Scope, bundle: &str) -> Result<()> {
        match self
            .pages
            .software
            .discard_upload(db, scope, bundle)
            .await?
        {
            Ok(()) => self.say(StatusKind::Success, format!("Removed {bundle}.")),
            Err(why) => self.say(StatusKind::Error, why),
        }
        Ok(())
    }

    pub(super) async fn body(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        display: &DisplayContext,
        active: bool,
        backup: Option<Html>,
        job: Html,
        extra_details: Html,
    ) -> Result<Html> {
        self.waiting.ready(db, scope).await?;
        self.github_columns.ready(db, scope).await?;
        let refresh = std::mem::take(&mut self.github_refresh);
        let facts = self
            .pages
            .software
            .releases_with(db, scope, refresh, self.github_prerelease)
            .await?;
        let code = {
            let prompt = self
                .pages
                .software
                .step_up
                .inline_prompt(scope, &[crate::STEP_UP], "/system/software?tab=releases")
                .await?;
            let slot = match prompt {
                bilibi_step_up::InlinePrompt::Hidden => bilibi_ui::StepUpSlot::Hidden,
                bilibi_step_up::InlinePrompt::Unavailable => bilibi_ui::StepUpSlot::Unavailable,
                bilibi_step_up::InlinePrompt::Setup { href } => {
                    bilibi_ui::StepUpSlot::Setup { href }
                }
                bilibi_step_up::InlinePrompt::Code { methods } => bilibi_ui::StepUpSlot::Code {
                    methods: methods
                        .iter()
                        .map(|method| {
                            bilibi_ui::ProofMethod::new(
                                method.id,
                                method.label,
                                method.code_length,
                                method.numeric,
                            )
                        })
                        .collect(),
                },
            };
            slot.render("github-step-up", &self.step_up_error)
                .map_err(|_| Error::Internal)?
        };
        let client = db.get().await?;
        let manages = authorize_operator(&**client, scope, MANAGE).await.is_ok();
        let instance = Instance::resolve(&self.pages.settings, &**client).await?;
        let update = &facts["update"];
        if update["state"] == "source_checkout" {
            let mut body = render(Facts {
                id: "software-update-versions",
                items: vec![Fact {
                    id: "software-update-installed",
                    title: "Installed version",
                    value: Html::text(update["current"].as_str().unwrap_or("Unknown")),
                }],
            })?;
            body.push(&render(Alert {
                kind: StatusKind::Info,
                id: "software-source-checkout",
                body: Html::text(
                    "This is a development server running from source. Packaged release updates do not apply here — update from your source checkout instead.",
                ),
                ..Alert::default()
            })?);
            return Ok(body);
        }
        let release = &update["release"];
        let latest = match (
            facts["github"]["repository"].as_str(),
            release["tag"].as_str(),
        ) {
            (Some(repository), Some(tag)) => render(ActionLink {
                id: "software-latest-notes",
                href: &format!("https://github.com/{repository}/releases/tag/{tag}"),
                title: "Release notes",
                body: Html::text(tag),
                ..ActionLink::default()
            })?,
            _ if facts["github"]["repository"].as_str().is_none() => {
                Html::text("No update source is set. Set up release trust on the server.")
            }
            _ if update["reason"] == "no_stable_release" => {
                Html::text("No releases found. Publish a release to the update source.")
            }
            _ if update["reason"] == "source_not_accepted" => {
                Html::text("The update source is not trusted. Check release trust on the server.")
            }
            _ => Html::text("Update status unavailable. See GitHub releases for details."),
        };
        let mut items = vec![
            Fact {
                id: "software-update-installed",
                title: "Installed version",
                value: Html::text(update["current"].as_str().unwrap_or("Unknown")),
            },
            Fact {
                id: "software-update-latest",
                title: "Latest version",
                value: latest,
            },
        ];
        items.extend(backup.map(|value| Fact {
            id: "software-last-backup",
            title: "Last good backup",
            value,
        }));
        let mut body = render(Facts {
            id: "software-update-versions",
            items,
        })?;
        if update["reason"] == "unknown_installed_release" {
            body.push(&render(Alert {
                kind: StatusKind::Info,
                id: "software-unknown-release",
                body: Html::text(
                    "This server was not installed from a tracked release package, so it cannot compare its version automatically. Install a release below to start tracking updates.",
                ),
                ..Alert::default()
            })?);
        }
        if manages {
            if !active && update["state"] == "ready" {
                let asset = &update["asset"];
                body.push(&Self::github_review_form(
                    asset,
                    asset["repository_id"].as_i64().ok_or(Error::Internal)?,
                    asset["asset"].as_i64().ok_or(Error::Internal)?,
                    "software-update",
                    &format!(
                        "Update to {}",
                        release["tag"].as_str().ok_or(Error::Internal)?
                    ),
                )?);
            }
            body.push(&render(UpdatePrompt {
                id: "software-update-prompt",
                label: "AI prompt to check for updates",
                copy_label: "Copy AI update prompt",
                prompt: &format!(
                    "Check the Bilibi server at {} for an update and show me the install review.",
                    instance.origin
                ),
            })?);
        }
        body.push(&job);
        let mut source = self.source_section(&facts, manages, code, scope.csrf.as_str())?;
        source.push(&render(Fold {
            id: "software-security-details",
            title: "Security details",
            body: self.trust_section(&facts, display)?,
            ..Fold::default()
        })?);
        body.push(&render(Fold {
            id: "software-update-source",
            title: "Update source",
            open: self.github_error.is_some() || !self.step_up_error.is_empty(),
            body: source,
            ..Fold::default()
        })?);
        let mut files = self.github_section(&facts, manages)?;
        if manages {
            files.push(&self.upload_section(&instance)?);
        }
        if facts["uploads"]
            .as_array()
            .is_some_and(|uploads| !uploads.is_empty())
        {
            files.push(&self.waiting_section(&facts, manages)?);
        }
        body.push(&render(Fold {
            id: "software-release-files",
            title: "Choose a release file",
            body: files,
            ..Fold::default()
        })?);
        body.push(&render(Fold {
            id: "software-release-history",
            title: "Installation and backup history",
            body: extra_details,
            ..Fold::default()
        })?);
        if let Some(paths) = &self.pages.software.paths {
            body.push(&render(Fold {
                id: "software-release-terminal",
                title: "Update from the server terminal",
                body: {
                    let explanation = match facts["release_trust"]["minimum_tag"].as_str() {
                        Some(tag) if tag.starts_with("nightly-") => "This command stops on a nightly server. Use the Releases tab to review and install a nightly file.",
                        Some(_) => "This command shows an install review for the newest trusted stable application release when an update is available. After you approve it with fresh 2FA, the installer backs up the database and installs the release. It switches back if the new release fails its check.",
                        None => "Set up release trust before updating from the terminal.",
                    };
                    let mut content = Html::text(explanation);
                    content.push(&render(TerminalCommand {
                        id: "software-terminal-update",
                        command: &format!("sudo bilibi update {}", paths.name),
                    })?);
                    content
                },
                ..Fold::default()
            })?);
        }
        Ok(body)
    }
    /// The file input for a release file, for a server owner.
    fn upload_section(&self, instance: &Instance) -> Result<Html> {
        let archive = self
            .uploads
            .input(UPLOAD, "release-files-upload")
            .label("Release file")
            .hint("Choose a tested .tar.gz release file, up to 64 MB.");
        let proof = self
            .uploads
            .input(PROOF, "release-files-proof")
            .label("Operator proof")
            .hint("Required when Release trust says Operator key: choose the .proof.json published beside this exact archive.");
        let server_files = self
            .uploads
            .input(SERVER_FILES, "release-files-server")
            .label("Server files")
            .hint("Optional. Choose bilibi-server-tools.tar.gz and the bilibi-installer file of the same release, with their .proof.json files if you use an operator key. They update the service file, the server commands and the backup job.");
        let mut inputs = render(archive)?;
        inputs.push(&render(proof)?);
        inputs.push(&render(server_files)?);
        let form = render(Form {
            id: "release-files-upload-form",
            event: "upload_release",
            body: inputs,
            actions: render(Button {
                id: "release-files-upload-submit",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Receiving…",
                body: Html::text("Upload file"),
                ..Button::default()
            })?,
            ..Form::default()
        })?;
        let description = format!(
            "Upload a tested update for {}, then review and install it below.",
            instance.origin
        );
        section(
            "release-files-upload-card",
            "Release upload",
            &description,
            Html::default(),
            false,
            form,
        )
    }

    fn trust_section(&self, facts: &Value, display: &DisplayContext) -> Result<Html> {
        let trust = &facts["release_trust"];
        let kind = match trust["kind"].as_str() {
            Some("github") => "GitHub artifact attestations",
            Some("operator") => "Operator Ed25519 key",
            _ => "Not set",
        };
        let repository = match (
            trust["repository"].as_str(),
            trust["repository_id"].as_i64(),
        ) {
            (Some(name), Some(id)) => format!("{name} ({id})"),
            _ => "Not set".into(),
        };
        let fingerprint = trust["fingerprint"].as_str().unwrap_or("Not applicable");
        let body = render(Facts {
            id: "software-release-trust-facts",
            items: vec![
                Fact {
                    id: "software-release-trust-kind",
                    title: "Proof",
                    value: Html::text(kind),
                },
                Fact {
                    id: "software-release-trust-repository",
                    title: "Repository",
                    value: Html::text(&repository),
                },
                Fact {
                    id: "software-release-trust-workflow",
                    title: "Workflow",
                    value: Html::text(trust["workflow"].as_str().unwrap_or("Not set")),
                },
                Fact {
                    id: "software-release-trust-minimum-tag",
                    title: "Oldest accepted tag",
                    value: Html::text(trust["minimum_tag"].as_str().unwrap_or("Not set")),
                },
                Fact {
                    id: "software-release-trust-fingerprint",
                    title: "Key fingerprint",
                    value: Html::text(fingerprint),
                },
                Fact {
                    id: "software-release-trust-highest-tag",
                    title: "Highest admitted tag",
                    value: Html::text(trust["highest_admitted_tag"].as_str().unwrap_or("None yet")),
                },
                Fact {
                    id: "software-release-trust-changed-at",
                    title: "Trusted since",
                    value: match trust["changed_at"]
                        .as_str()
                        .and_then(|raw| raw.parse::<Timestamp>().ok())
                    {
                        Some(at) => {
                            let rendered = display.render(at, Format::DateTime, Precision::Minute);
                            let instant = Instant::new(
                                &rendered.iso,
                                &rendered.text,
                                &rendered.company,
                                &rendered.utc,
                                rendered.mode.as_str(),
                            );
                            render(InstantView {
                                id: "software-release-trust-changed-at-time",
                                instant: &instant,
                            })?
                        }
                        None => Html::text(trust["changed_at"].as_str().unwrap_or("Not recorded")),
                    },
                },
                Fact {
                    id: "software-release-trust-changed-by",
                    title: "Changed by",
                    value: Html::text(trust["changed_by"].as_str().unwrap_or("Not recorded")),
                },
            ],
        })?;
        section(
            "software-release-trust",
            "Release trust",
            trust["message"]
                .as_str()
                .unwrap_or("Only the installation owner can change release trust."),
            Html::default(),
            false,
            body,
        )
    }
    /// The uploaded release files waiting for an install.
    fn waiting_section(&self, facts: &Value, manages: bool) -> Result<Html> {
        let mut rows = Vec::new();
        for upload in facts["uploads"].as_array().into_iter().flatten() {
            let bundle = upload["bundle"].as_str().unwrap_or("").to_owned();
            let sha = upload["sha256"].as_str().unwrap_or("");
            let id = format!("release-files-waiting-{}", bundle.replace('_', "-"));
            let remove = if manages {
                render(IconButton {
                    id: &format!("{id}-remove"),
                    event: "discard_upload",
                    data_role: "write",
                    name: "value",
                    value: &bundle,
                    title: "Remove upload",
                    ..IconButton::delete("Remove upload")
                })?
            } else {
                Html::default()
            };
            let mut row = FlexRow::new(bundle.clone())
                .slot("bundle", Html::text(&bundle))
                .slot(
                    "release",
                    Html::text(
                        &upload["release"]
                            .as_u64()
                            .map_or(String::new(), |n| n.to_string()),
                    ),
                )
                .slot(
                    "from",
                    Html::text(upload["from"]["label"].as_str().unwrap_or("")),
                )
                .slot(
                    "platform",
                    Html::text(&describe_platform(&upload["platform"])),
                )
                .slot(
                    "domains",
                    Html::text(describe_domains(&upload["domains"]).trim_start_matches(" with ")),
                )
                .slot(
                    "checksum",
                    Html::text(&sha.chars().take(12).collect::<String>()),
                );
            row.dom_id = Some(id);
            row.actions = remove;
            rows.push(row);
        }
        let mut table = FlexTable::new(
            "release-files-waiting-table",
            self.waiting.flex_columns(),
            rows,
        );
        table.event = "grid_waiting";
        self.waiting.apply_to(&mut table);
        table.framed = false;
        table.actions = manages;
        table.caption = "Uploaded releases";
        table.empty = Some(TableEmpty::Content(Html::text(
            "No release file is waiting here.",
        )));
        section(
            "release-files-waiting-card",
            "Uploaded releases",
            "Choose a file below to review and install it.",
            Html::default(),
            true,
            render(table)?,
        )
    }
    fn source_section(&self, facts: &Value, manages: bool, code: Html, csrf: &str) -> Result<Html> {
        let github = &facts["github"];
        let repository = github["repository"].as_str().unwrap_or("Not set");
        let minutes = github["refresh_minutes"].as_i64().unwrap_or(15);
        let trust = match facts["release_trust"]["kind"].as_str() {
            Some("github") => "Trusts releases with GitHub attestations.",
            Some("operator") => "Trusts releases signed by the operator key.",
            _ => facts["release_trust"]["message"]
                .as_str()
                .unwrap_or("Release trust is not set."),
        };
        let mut items = vec![
            Fact {
                id: "release-source-repository",
                title: "Repository",
                value: Html::text(repository),
            },
            Fact {
                id: "release-source-trust",
                title: "Trust",
                value: Html::text(trust),
            },
        ];
        if !manages {
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            items.push(Fact {
                id: "release-source-interval",
                title: "Release list refresh interval",
                value: Html::text(&format!("{minutes} {unit}")),
            });
        }
        let mut body = render(Facts {
            id: "release-source-facts",
            items,
        })?;
        if manages {
            let minutes_field = Field::in_form("github", "refresh_minutes")
                .id("release-files-github-minutes")
                .label("Release list refresh interval (minutes)")
                .kind(InputKind::Number)
                .value(minutes.to_string())
                .wrapper_class("mb-0 w-full sm:w-72")
                .attr("min", "1")
                .attr("max", "1440");
            let mut fields = render(minutes_field)?;
            if !code.is_empty() {
                fields.push(&code);
            }
            let actions = render(Button {
                id: "release-files-github-save",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Saving…",
                body: Html::text("Save"),
                ..Button::default()
            })?;
            body.push(
                &Form {
                    id: "release-files-github-form",
                    event: "github_source",
                    class: "mt-2",
                    body: fields,
                    actions,
                    ..Form::default()
                }
                .posting(csrf)
                .map_err(|_| Error::Internal)?,
            );
        }
        Ok(body)
    }

    /// Release files offered by the configured repository.
    fn github_section(&self, facts: &Value, manages: bool) -> Result<Html> {
        let github = &facts["github"];
        let accepted = github["accepted"].as_bool() == Some(true);
        let identity_changed = github["identity_changed"].as_bool() == Some(true);
        let body = self.github_table(
            github,
            manages && accepted && !identity_changed,
            github["repository_id"].as_i64().unwrap_or(0),
        )?;
        let mut actions = render(Button {
            id: "release-files-github-refresh",
            button_type: "button",
            event: "refresh_github",
            working: "Checking…",
            body: Html::text("Refresh"),
            ..Button::default()
        })?;
        if facts["release_trust"]["minimum_tag"]
            .as_str()
            .is_some_and(|tag| !tag.starts_with("nightly-"))
        {
            actions.push(&render(Button {
                id: "release-files-github-prerelease",
                button_type: "button",
                event: "github_prerelease",
                body: Html::text(if self.github_prerelease {
                    "Show stable releases"
                } else {
                    "Show pre-releases"
                }),
                ..Button::default()
            })?);
        }
        let has_files = github["releases"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty());
        let description = if has_files {
            match (github["stale"] == true, github["message"].as_str()) {
                (true, Some(message)) => format!("Showing saved release files. {message}"),
                (true, None) => "Showing saved release files.".into(),
                (false, Some(message)) => message.to_owned(),
                (false, None) => "Choose a release to review and install.".into(),
            }
        } else {
            String::new()
        };
        section(
            "release-files-github",
            "GitHub releases",
            &description,
            actions,
            false,
            body,
        )
    }
    fn github_table(&self, github: &Value, can_review: bool, repository_id: i64) -> Result<Html> {
        let mut rows = Vec::new();
        for release in github["releases"].as_array().into_iter().flatten() {
            let asset = release["asset_id"].as_i64().unwrap_or(0);
            let digest = release["digest"].as_str().unwrap_or("");
            let published = release["published_at"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(10)
                .collect::<String>();
            let tag = release["tag"].as_str().unwrap_or("");
            let tag_text = if release["prerelease"].as_bool() == Some(true) {
                format!("{tag} (pre-release)")
            } else {
                tag.to_owned()
            };
            let mut row = FlexRow::new(asset.to_string())
                .slot(
                    "asset",
                    Html::text(&format!(
                        "{repository_id}/{}/{}",
                        release["release_id"], asset
                    )),
                )
                .slot(
                    "installed",
                    Html::text(if release["installed"] == true {
                        "Yes"
                    } else {
                        ""
                    }),
                )
                .slot("tag", Html::text(&tag_text))
                .slot(
                    "target",
                    Html::text(crate::github::describe_target(
                        release["target"].as_str().unwrap_or(""),
                    )),
                )
                .slot("file", Html::text(release["name"].as_str().unwrap_or("")))
                .slot("digest", Html::text(digest))
                .slot("published", Html::text(&published));
            row.dom_id = Some(format!("release-files-github-row-{asset}"));
            if can_review && release["installed"] != true {
                row.actions = Self::github_review_form(
                    release,
                    repository_id,
                    asset,
                    &format!("release-files-github-{asset}"),
                    "Review",
                )?;
            }
            rows.push(row);
        }
        let empty_list = rows.is_empty();
        let mut table = FlexTable::new(
            "release-files-github-table",
            self.github_columns.flex_columns(),
            rows,
        );
        table.event = "grid_github";
        self.github_columns.apply_to(&mut table);
        table.framed = false;
        table.actions = can_review;
        table.caption = "GitHub releases";
        if empty_list {
            let empty = github["message"].as_str().unwrap_or(
                if github["repository"]
                    .as_str()
                    .is_some_and(|name| !name.is_empty())
                {
                    "No setup file for this server is in the list."
                } else {
                    "No GitHub repository is set."
                },
            );
            table.empty = Some(TableEmpty::Content(Html::text(empty)));
        }
        render(table)
    }
    fn github_review_form(
        release: &Value,
        repository_id: i64,
        asset: i64,
        id: &str,
        label: &str,
    ) -> Result<Html> {
        let pairs = [
            ("asset", asset.to_string()),
            ("repository_id", repository_id.to_string()),
            (
                "release_id",
                release["release_id"].as_i64().unwrap_or(0).to_string(),
            ),
            ("tag", release["tag"].as_str().unwrap_or("").to_owned()),
            (
                "target",
                release["target"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "digest",
                release["digest"].as_str().unwrap_or("").to_owned(),
            ),
        ];
        let mut body = Html::EMPTY;
        for (name, value) in pairs {
            body.push(&render(
                Field::named(name)
                    .id(format!("{id}-{name}"))
                    .kind(InputKind::Hidden)
                    .value(value),
            )?);
        }
        let form_id = format!("{id}-form");
        let button_id = format!("{id}-review");
        render(Form {
            id: &form_id,
            event: "request_install",
            body,
            actions: render(Button {
                id: &button_id,
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Reviewing…",
                body: Html::text(label),
                ..Button::default()
            })?,
            ..Form::default()
        })
    }
}

fn section(
    id: &str,
    title: &str,
    description: &str,
    actions: Html,
    flat: bool,
    body: Html,
) -> Result<Html> {
    let heading = format!("{id}-heading");
    let mut section = render(SectionHeading {
        title,
        id: &heading,

        description,
        actions,
        ..SectionHeading::default()
    })?;
    section.push(&render(Card {
        id,
        inner_class: if flat { "p-0" } else { "" },
        body,
        ..Card::default()
    })?);
    Ok(section)
}

impl ReleaseFiles {
    /// Handles release controls within the one mounted Software page.
    pub(super) async fn event(&mut self, request: &mut LiveRequest<'_, Scope>) -> Result<bool> {
        {
            let client = request.db.get().await?;
            authorize_operator(&**client, request.scope, VIEW).await?;
        }
        if let LiveInput::Event(value) = request.input {
            let values =
                bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
            let get = |key: &str| values.get(key).map(String::as_str).unwrap_or("");
            match value["type"].as_str().unwrap_or("") {
                "github_source" => {
                    let mut input = json!({});
                    if let Ok(minutes) = get("github[refresh_minutes]").trim().parse::<i64>() {
                        input["refresh_minutes"] = json!(minutes);
                    } else if !get("github[refresh_minutes]").trim().is_empty() {
                        self.github_error = Some(
                            "Enter how many minutes to wait between GitHub checks, from 1 to 1440. 15 checks about four times an hour."
                                .into(),
                        );
                        self.say(
                            StatusKind::Error,
                            "Enter how many minutes to wait between GitHub checks, from 1 to 1440. 15 checks about four times an hour.",
                        );
                        return Ok(true);
                    }
                    let post = bilibi_ui::StepUpCode::posted(value);
                    let scope =
                        bilibi_step_up::present_inline(request.scope, post.code, post.method);
                    self.step_up_error.clear();
                    self.github_save(request, "github_source", input, &scope, post.field_posted)
                        .await?;
                }
                "refresh_github" => self.github_refresh = true,
                "github_prerelease" => self.github_prerelease = !self.github_prerelease,
                "upload_release" => self.upload(request.db, request.scope).await?,
                "discard_upload" => {
                    let bundle = get("value").to_owned();
                    self.discard(request.db, request.scope, &bundle).await?;
                }
                "grid_waiting" => {
                    if let ColumnsOutcome::Sort(_) = self
                        .waiting
                        .handle(request.db, request.scope, &values)
                        .await
                    {
                        return Err(Error::Invalid);
                    }
                }
                "grid_github" => {
                    if let ColumnsOutcome::Sort(_) = self
                        .github_columns
                        .handle(request.db, request.scope, &values)
                        .await
                    {
                        return Err(Error::Invalid);
                    }
                }
                "clear-flash"
                    if self
                        .flash
                        .as_ref()
                        .is_some_and(|(kind, _)| kind.name() == get("key")) =>
                {
                    self.flash = None;
                }
                _ => return Ok(false),
            }
        }
        Ok(true)
    }
}

fn describe_platform(platform: &Value) -> String {
    match platform["version"].as_str() {
        Some(version) => format!("Bilibi {version}"),
        None => "Not recorded".to_owned(),
    }
}
fn describe_domains(domains: &Value) -> String {
    let list: Vec<String> = domains
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some(format!(
                "{} {}",
                d["id"].as_str()?,
                d["version"].as_str().unwrap_or("?")
            ))
        })
        .collect();
    if list.is_empty() {
        String::new()
    } else {
        format!(" with {}", list.join(", "))
    }
}
