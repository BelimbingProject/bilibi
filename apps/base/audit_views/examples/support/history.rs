//! What the History walkthroughs share: a signed-in reader who opens the panel
//! the host mounts and the operation AI connections read, and one audited
//! change written as an owner writes it.
use bilibi_agent_api::Registry;
use bilibi_database::{Change, Db, Error, MutationBoundary};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

pub type Failure = Box<dyn std::error::Error>;

#[derive(Default)]
pub struct Proof {
    pub failed: Vec<String>,
}
impl Proof {
    pub fn check(&mut self, label: &str, ok: bool) {
        println!("{} {label}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failed.push(label.into());
        }
    }
}

pub struct Reader<'a> {
    pub app: &'a bilibi_web::App,
    pub token: String,
    pub scope: Scope,
}
impl<'a> Reader<'a> {
    pub async fn sign_in(
        app: &'a bilibi_web::App,
        db: &mut Db,
        email: &str,
    ) -> Result<Self, Failure> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok(Self {
            app,
            token: login.token,
            scope,
        })
    }

    /// The panel drawn for this reader, or its refusal.
    pub async fn panel(
        &self,
        db: &mut Db,
        operation: &'static str,
        path: &[(&str, &str)],
    ) -> Result<Result<String, Error>, Failure> {
        let service = self
            .app
            .services
            .get::<PageService<Scope, Error>>("base/audit_views.history")?;
        let path: HashMap<String, String> = path
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let mounted = service
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(&self.scope),
                path: &path,
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await;
        let mut panel = match mounted {
            Ok(panel) => panel.ok_or("the History panel did not mount")?,
            Err(error) => return Ok(Err(error)),
        };
        Ok(panel
            .update(LiveRequest {
                db,
                scope: &self.scope,
                credential: &self.token,
                input: LiveInput::Refresh,
            })
            .await
            .map(|body| body.html))
    }

    /// The History the host mounts on a page.
    pub async fn page(
        &self,
        db: &mut Db,
        service: &str,
        operation: &'static str,
        address: Value,
    ) -> Result<Result<String, Error>, Failure> {
        self.panel(
            db,
            "page",
            &[
                ("panel", "page-history"),
                ("service", service),
                ("operation", operation),
                ("address", &address.to_string()),
            ],
        )
        .await
    }
    /// What an AI connection of this reader reads for a page.
    pub async fn ai(&self, db: &mut Db, page: &str) -> Result<Option<String>, Failure> {
        let registry = self
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry
            .read(
                db,
                &self.scope,
                "base.audit_views.record.history",
                &json!({"page": page}),
            )
            .await
            .ok()
            .map(|answer| answer["result"].to_string()))
    }
}

pub fn shows(trail: &Result<String, Error>, text: &str) -> bool {
    trail.as_ref().is_ok_and(|html| html.contains(text))
}
pub fn refused(trail: &Result<String, Error>) -> bool {
    matches!(
        trail,
        Err(Error::Forbidden | Error::NotFound | Error::Invalid)
    )
}

/// One audited change, as the kind's owner writes it.
pub async fn write(
    db: &mut Db,
    boundary: &MutationBoundary,
    writer: &Scope,
    kind: &'static str,
    id: i64,
    old: Value,
    new: Value,
) -> Result<(), Failure> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, writer.mutation_context("walkthrough.page-history"))
        .await?;
    tx.mutate(move |_| {
        Box::pin(async move {
            Ok((
                (),
                vec![Change {
                    kind: kind.into(),
                    id,
                    old,
                    new,
                }],
            ))
        })
    })
    .await?;
    tx.commit().await?;
    Ok(())
}
