//! A person's AI connections through their own first-run steps in the browser:
//! linking their login to their Person and taking their first desk end none of
//! them. Clearing or replacing the Person, and a link or desk somebody else
//! changes, still end them with the account's sessions.
use super::{page_for, Error, Pages};
use bilibi_agent_api::page::PageContracts;
use bilibi_core::agent::{AgentAccess, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_party_ids::PersonId;
use bilibi_tenancy::Scope;
use bilibi_user::UserService;
use serde_json::{json, Value};
use tokio_postgres::Client;

const OWN: i64 = 9701;
const COLLEAGUE: i64 = 9702;
/// The Persons the two accounts are linked to, and one to replace a link with.
const PERSONS: [i64; 3] = [9701, 9702, 9703];

pub(super) struct Check<'a> {
    pub app: &'a bilibi_web::App,
    pub users: &'a UserService,
    pub pages: &'a Pages,
    pub contracts: &'a PageContracts,
    pub sql: &'a Client,
}

struct Browser {
    token: String,
    scope: Scope,
}

/// One connected AI: its row and its access token.
struct Connected {
    id: i64,
    access_token: String,
}

impl Check<'_> {
    async fn sign_in(&self, db: &mut Db, user: i64) -> Result<Browser, Error> {
        let login = self
            .users
            .login(
                db,
                &format!("connected-{user}@example.test"),
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await?;
        let scope = self.app.security.guard(db, &login.token).await?;
        Ok(Browser {
            token: login.token,
            scope,
        })
    }

    fn access(&self) -> Result<std::sync::Arc<AgentAccess>, Error> {
        Ok(self.app.services.get::<AgentAccess>("core/agent.grants")?)
    }

    async fn connect(
        &self,
        db: &mut Db,
        browser: &Browser,
        label: &str,
    ) -> Result<Connected, Error> {
        let access = self.access()?;
        let device = access.start_device(db, CLIENT_ID, label).await?;
        access
            .decide(db, &browser.scope, &device.user_code, Decision::Approve)
            .await?;
        self.sql
            .execute(
                "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
                &[],
            )
            .await?;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        let claims = access.authenticate(db, &tokens.access_token, None).await?;
        Ok(Connected {
            id: claims.connection,
            access_token: tokens.access_token,
        })
    }

    /// The Person an AI request now runs as: the token it already holds must
    /// still be accepted.
    async fn works(&self, db: &mut Db, connection: &Connected) -> Result<Option<i64>, Error> {
        let access = self.access()?;
        let claims = access
            .authenticate(db, &connection.access_token, None)
            .await?;
        let scope = access.seal(db, &claims, "own-steps", None).await?;
        Ok(scope.actor().person().map(PersonId::get))
    }

    async fn ended(&self, db: &mut Db, connection: &Connected, by: &str) -> Result<(), Error> {
        let answer = self
            .access()?
            .authenticate(db, &connection.access_token, None)
            .await;
        match answer {
            Err(OAuthError::ConnectionEnded {
                connection: id,
                end_reason: Some(reason),
            }) if id == connection.id && reason == "account_change" => Ok(()),
            other => Err(format!("{by} must end the AI connection: {:?}", other.err()).into()),
        }
    }

    async fn signed_in(&self, db: &mut Db, browser: &Browser) -> bool {
        self.app.security.guard(db, &browser.token).await.is_ok()
    }

    async fn send(
        &self,
        db: &mut Db,
        browser: &Browser,
        operation: &'static str,
        person: i64,
        events: &[Value],
    ) -> Result<String, Error> {
        page_for(
            db,
            self.pages,
            self.contracts,
            &browser.scope,
            &browser.token,
            (operation, person),
            events,
        )
        .await
    }

    async fn clear_person(&self, user: i64) -> Result<(), Error> {
        self.sql
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=$1",
                &[&user],
            )
            .await?;
        self.sql
            .execute(
                "UPDATE users SET person_id=NULL,last_desk_id=NULL WHERE id=$1",
                &[&user],
            )
            .await?;
        Ok(())
    }

    async fn person_of(&self, user: i64) -> Result<Option<i64>, Error> {
        Ok(self
            .sql
            .query_one("SELECT person_id FROM users WHERE id=$1", &[&user])
            .await?
            .get(0))
    }

    /// Two apps and a second browser are connected before the step; both apps
    /// and the browser that takes the step stay, as the account's new Person.
    async fn both_stay(
        &self,
        db: &mut Db,
        step: &str,
        browser: &Browser,
        apps: [&Connected; 2],
    ) -> Result<(), Error> {
        let person = self.person_of(OWN).await?;
        assert!(person.is_some(), "{step}: no Person was linked");
        for app in apps {
            assert_eq!(
                self.works(db, app).await?,
                person,
                "{step}: an AI connection must work as the new Person"
            );
        }
        assert!(
            self.signed_in(db, browser).await,
            "{step}: the browser that took it was signed out"
        );
        Ok(())
    }

    pub(super) async fn run(&self, db: &mut Db) -> Result<(), Error> {
        for user in [OWN, COLLEAGUE] {
            self.sql
                .batch_execute(&format!(
                    "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
                     SELECT {user},kind,'connected-{user}@example.test',password_hash,1 FROM user_identities WHERE id=4; \
                     INSERT INTO users(id,tenant_id,identity_id,name) OVERRIDING SYSTEM VALUE VALUES({user},1,{user},'Connected {user}');"
                ))
                .await?;
        }
        for person in PERSONS {
            self.sql
                .batch_execute(&format!(
                    "INSERT INTO persons(id,tenant_id,name,kind,code) OVERRIDING SYSTEM VALUE VALUES({person},1,'Connected {person}','human','connected-{person}');"
                ))
                .await?;
        }
        // The fixture's grant-all admin role: this person sets themselves up.
        self.sql
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,4)",
                &[&OWN],
            )
            .await?;

        // Linking one's own login to a Person, from that contact's Accounts panel.
        let (asking, elsewhere) = (self.sign_in(db, OWN).await?, self.sign_in(db, OWN).await?);
        let here = self.connect(db, &asking, "Own link app").await?;
        let there = self.connect(db, &elsewhere, "Own link other app").await?;
        assert_eq!(self.works(db, &here).await?, None);
        let link = [
            json!({"type":"open_link_account"}),
            json!({"type":"link_self"}),
        ];
        let html = self
            .send(db, &asking, "person_accounts", PERSONS[0], &link)
            .await?;
        assert!(
            html.contains("User link updated."),
            "the login was not linked"
        );
        assert_eq!(self.person_of(OWN).await?, Some(PERSONS[0]));
        self.both_stay(db, "linking one's own login", &asking, [&here, &there])
            .await?;
        println!(
            "PASS: linking one's own login to a Person keeps the session and every AI connection"
        );

        // Replacing one's own Person is a new identity, not a first one.
        let linked = self.sign_in(db, OWN).await?;
        self.users
            .link_person(db, &linked.scope, OWN, PersonId::new(PERSONS[2])?)
            .await
            .map_err(|error| format!("replacing one's own Person: {error:?}"))?;
        for app in [&here, &there] {
            self.ended(db, app, "replacing one's own Person").await?;
        }
        assert!(!self.signed_in(db, &linked).await);
        println!("PASS: replacing one's own Person ends the session and the AI connections");

        // Clearing it does too, from the same panel.
        let linked = self.sign_in(db, OWN).await?;
        let app = self.connect(db, &linked, "Own unlink app").await?;
        let unlink = [
            json!({"type":"clear_notice"}),
            json!({"type":"request_unlink","id":OWN.to_string()}),
            json!({"type":"unlink_self"}),
        ];
        // The panel is read again after the write, by a session that has ended.
        let _ = self
            .send(db, &linked, "person_accounts", PERSONS[2], &unlink)
            .await;
        assert_eq!(self.person_of(OWN).await?, None);
        self.ended(db, &app, "removing one's own link").await?;
        assert!(!self.signed_in(db, &linked).await);
        println!("PASS: removing one's own link ends the session and the AI connections");

        // One's own first desk on `/users/{id}`, without a Person.
        self.clear_person(OWN).await?;
        let (asking, elsewhere) = (self.sign_in(db, OWN).await?, self.sign_in(db, OWN).await?);
        let here = self.connect(db, &asking, "Own desk app").await?;
        let there = self.connect(db, &elsewhere, "Own desk other app").await?;
        let desk = [
            json!({"type":"desk_open_add"}),
            json!({"type":"desk_picker_pick","value":"1"}),
            json!({"type":"desk_assign_many"}),
        ];
        let html = self.send(db, &asking, "user_desks", OWN, &desk).await?;
        assert!(
            html.contains("Desk assigned."),
            "the first desk was not given"
        );
        assert_eq!(self.person_of(OWN).await?, None);
        for app in [&here, &there] {
            assert_eq!(self.works(db, app).await?, None);
        }
        assert!(
            self.signed_in(db, &asking).await,
            "taking one's own first desk must keep the browser signed in"
        );
        println!("PASS: taking one's own first desk keeps the session and every AI connection");

        self.somebody_else(db).await
    }

    /// The same steps taken for a colleague, and the removal of their desk.
    async fn somebody_else(&self, db: &mut Db) -> Result<(), Error> {
        let manager = self.sign_in(db, OWN).await?;

        let colleague = self.sign_in(db, COLLEAGUE).await?;
        let app = self.connect(db, &colleague, "Colleague link app").await?;
        self.users
            .link_person(db, &manager.scope, COLLEAGUE, PersonId::new(PERSONS[1])?)
            .await
            .map_err(|error| format!("linking a colleague: {error:?}"))?;
        self.ended(db, &app, "somebody else's link").await?;
        assert!(!self.signed_in(db, &colleague).await);
        println!("PASS: somebody else linking the login ends its session and AI connections");

        for company in [1, 2] {
            self.users
                .set_desk(db, &manager.scope, company, COLLEAGUE, true)
                .await?;
        }
        let colleague = self.sign_in(db, COLLEAGUE).await?;
        let app = self.connect(db, &colleague, "Colleague seated app").await?;
        self.users
            .set_desk(db, &manager.scope, 2, COLLEAGUE, false)
            .await?;
        self.ended(db, &app, "a removed desk").await?;
        assert!(!self.signed_in(db, &colleague).await);
        println!("PASS: a removed desk ends the session and the AI connections");

        self.clear_person(COLLEAGUE).await?;
        let colleague = self.sign_in(db, COLLEAGUE).await?;
        let app = self.connect(db, &colleague, "Colleague desk app").await?;
        let desk = [
            json!({"type":"desk_open_add"}),
            json!({"type":"desk_picker_pick","value":"1"}),
            json!({"type":"desk_assign_many"}),
        ];
        let html = self
            .send(db, &manager, "user_desks", COLLEAGUE, &desk)
            .await?;
        assert!(html.contains("Desk assigned."), "the colleague got no desk");
        assert_eq!(self.person_of(COLLEAGUE).await?, None);
        assert_eq!(self.works(db, &app).await?, None);
        assert!(self.signed_in(db, &colleague).await);
        println!(
            "PASS: adding a desk for an unlinked colleague needs no Person and keeps sessions"
        );
        Ok(())
    }
}
