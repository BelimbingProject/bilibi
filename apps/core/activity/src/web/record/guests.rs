//! The guests card and adding a guest.
use super::*;

impl Detail {
    /// Adds a guest (`pick_guest`: a person; `add_guest_email`: an address).
    pub(super) async fn add_guest(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        guest: Value,
    ) -> Result<()> {
        match self
            .submit(
                db,
                scope,
                credential,
                event,
                "core.activity.add_guest",
                json!({"id": self.id, "guest": guest}),
            )
            .await?
        {
            Ok(_) => {
                self.guest_query.clear();
                self.guest_hits.clear();
                self.guest_email.clear();
                self.flash = Some((StatusKind::Success, "Guest added.".into()));
            }
            Err(refusal) => self.flash = Some((StatusKind::Error, Self::refused(refusal))),
        }
        Ok(())
    }

    /// The guests: who, their role, their answer, invitation status, and a
    /// warning on a guest with no usable email address. Editors add a person
    /// or an address and remove anyone but the assignee. Account guests
    /// answer for themselves.
    pub(super) async fn guests(
        &self,
        db: &mut Db,
        scope: &Scope,
        a: &Activity,
        (guests, availability): (&[GuestRow], Option<&crate::Availability>),
        (emails, creatable, latest_attempts): (
            &HashMap<i64, String>,
            &std::collections::HashSet<i64>,
            &HashMap<i64, InviteAttempt>,
        ),
        clock: &Clock,
        editable: bool,
    ) -> Result<Html> {
        let users: Vec<i64> = guests.iter().filter_map(|g| g.user_id).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let people: Vec<Reference> = guests
            .iter()
            .filter_map(|g| {
                g.person
                    .map(|p| Reference::new("person", p.get().to_string()))
            })
            .collect();
        let named = self.pages.records.resolve(db, scope, &people).await?;
        let mut named = named.iter();
        let options: Vec<(&str, &str)> = Response::ALL
            .iter()
            .map(|r| (r.label(), r.code()))
            .collect();
        let mut items: Vec<(String, &str, Html)> = Vec::new();
        for guest in guests {
            let mut who = match (guest.user_id, guest.person, &guest.email) {
                (Some(user), _, _) => Html::text(&names.get(&user).cloned().unwrap_or_default()),
                (_, Some(_), _) => match named.next() {
                    Some(r) => {
                        render(r.pill(format!("activity-guest-{}-pill", guest.id), self.framed))?
                    }
                    None => Html::text("—"),
                },
                (_, _, Some(email)) => Html::text(email),
                _ => Html::text("—"),
            };
            let key = format!("response-{}", guest.id);
            let own = guest.user_id == Some(scope.user());
            let response = Response::parse(&guest.response).unwrap_or(Response::NoResponse);
            let badge = match response {
                Response::Accepted => BadgeKind::Success,
                Response::Declined => BadgeKind::Danger,
                Response::Tentative => BadgeKind::Warning,
                Response::NoResponse => BadgeKind::Neutral,
            };
            // An account guest answers for themselves; editors for anyone.
            // A plain select in its own change form: an inline choice's
            // trigger would cover the Remove button beside it.
            let answer = if a.shape().timed() && (editable || own) {
                let mut fields = render(
                    Field::in_form("answer", "guest")
                        .id(format!("activity-guest-{}-answer-guest", guest.id))
                        .kind(InputKind::Hidden)
                        .value(guest.id.to_string()),
                )?;
                fields.push(&render(
                    Field::in_form("answer", "response")
                        .id(format!("activity-guest-{}-answer", guest.id))
                        .label("Answer")
                        .kind(InputKind::Select)
                        .value(response.code())
                        .options(choices(&options))
                        .errors(match self.statuses.get(&key) {
                            CommitStatus::Error(message) => vec![message],
                            _ => Vec::new(),
                        }),
                )?);
                let mut answer = render(Form {
                    id: &format!("activity-guest-{}-answer-form", guest.id),
                    event: "respond",
                    change: true,
                    class: "mt-2",
                    body: fields,
                    ..Form::default()
                })?;
                answer.push(&render(CommitOutcome::saved(
                    format!("activity-guest-{}-answer-status", guest.id),
                    self.statuses.get(&key),
                ))?);
                answer
            } else if a.shape().timed() {
                render(Badge::status(badge, response.label()))?
            } else {
                Html::EMPTY
            };
            let diary = guest.user_id.and_then(|user| availability?.get(&user));
            if let Some(diary) = diary {
                who.push(&Html::text(" "));
                who.push(&super::availability::badge(diary)?);
            }
            let can_retry = editable
                && a.shape().timed()
                && !a.is_closed()
                && a.starts_at.is_some_and(|at| at > jiff::Timestamp::now());
            who.push(&invites::guest_status(
                guest,
                latest_attempts.get(&guest.id),
                emails.contains_key(&guest.id),
                a.shape().timed(),
                can_retry,
                clock,
            )?);
            if editable && guest.role != "assignee" {
                who.push(&Html::text(" "));
                let id = guest.id.to_string();
                who.push(&render(Button {
                    id: &format!("activity-guest-{}-remove", guest.id),
                    button_type: "button",
                    event: "remove_guest",
                    name: "guest",
                    value: &id,
                    working: "Removing…",
                    body: Html::text("Remove"),
                    ..Button::default()
                })?);
            }
            if creatable.contains(&guest.id) {
                who.push(&Html::text(" "));
                let id = guest.id.to_string();
                who.push(&render(Button {
                    id: &format!("activity-guest-{}-create-person", guest.id),
                    button_type: "button",
                    event: "request_person",
                    name: "guest",
                    value: &id,
                    body: Html::text("Create person"),
                    ..Button::default()
                })?);
            }
            if let Some(diary) = diary {
                who.push(&super::availability::entries(
                    clock,
                    &format!("guest-{}", guest.id),
                    diary,
                )?);
            }
            who.push(&answer);
            let role = match guest.role.as_str() {
                "creator" => "Creator",
                "assignee" => "Assignee",
                "related" => "Related",
                _ => "Guest",
            };
            items.push((format!("activity-guest-{}", guest.id), role, who));
        }
        let facts: Vec<Fact> = items
            .iter()
            .map(|(id, role, who)| Fact {
                title: role,
                id,
                value: who.clone(),
            })
            .collect();
        let mut body = render(SectionHeading {
            id: "activity-guests-heading",
            title: "Guests",
            ..SectionHeading::default()
        })?;
        body.push(&render(Facts {
            id: "activity-guest-facts",
            items: facts,
        })?);
        if editable && a.shape().timed() && !a.is_closed() {
            let mut fields = render(RecordPicker::new(
                "activity-guest",
                "guest",
                "person",
                "Add a person",
                &self.guest_query,
                &self.pages.records.picker_hits(&self.guest_hits),
                None,
                ("pick_guest", "clear_guest"),
                Vec::new(),
            ))?;
            fields.push(&render(
                Field::in_form("guest", "email")
                    .id("activity-guest-email")
                    .label("Or an email address")
                    .kind(InputKind::Email)
                    .value(&self.guest_email)
                    .attr("maxlength", "254")
                    .attr("data-debounce", "300"),
            )?);
            let add = render(Button {
                id: "activity-guest-add",
                button_type: "submit",
                working: "Adding…",
                body: Html::text("Add guest"),
                ..Button::default()
            })?;
            body.push(
                &Form {
                    id: "activity-guest-form",
                    event: "guest_change",
                    change: true,
                    class: "ui-before",
                    body: fields,
                    actions: add,
                }
                .submit_event("add_guest_email")
                .map_err(|_| Error::Internal)?,
            );
        }
        render(Card {
            id: "activity-guests",
            class: "ui-before",
            role: "region",
            labelledby: "activity-guests-heading",
            body,
            ..Card::default()
        })
    }
}
