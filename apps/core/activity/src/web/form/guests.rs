//! Choose colleagues before saving. Each redraw checks the draft interval
//! with the same diary read as the agent, without storing entries in the draft.
use super::{
    render, Choice, Db, Dialog, Error, Guest, Html, MultiSelect, Pages, Result, Scope, Shape, Value,
};
use crate::web::availability;
use bilibi_ui::Cluster;

impl Dialog {
    pub(super) fn colleague_event(&mut self, event: &str, value: &Value) -> Result<()> {
        if event == "colleague_search" {
            self.colleague_query = value["query"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(60)
                .collect();
            return Ok(());
        }
        let user = value["value"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or(Error::Invalid)?;
        self.guests
            .retain(|g| !matches!(g, Guest::User(id) if *id == user));
        if event == "colleague_pick" {
            if self.guests.len() >= crate::model::MAX_GUESTS {
                self.notice = format!("Choose up to {} guests.", crate::model::MAX_GUESTS);
            } else {
                self.guests.push(Guest::User(user));
            }
        }
        Ok(())
    }

    pub(super) async fn colleagues(
        &self,
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        prefix: &str,
    ) -> Result<Html> {
        let mut users: Vec<_> = self
            .guests
            .iter()
            .filter_map(|g| match g {
                Guest::User(id) => Some(*id),
                _ => None,
            })
            .collect();
        let planned = self.kind == Shape::Meeting
            || (self.kind == Shape::Call && self.value("status") == "planned");
        if !planned && users.is_empty() {
            return Ok(Html::EMPTY);
        }
        let selected = users.len();
        if let Some((id, _)) = self
            .assignee
            .as_ref()
            .filter(|(id, _)| *id != scope.user() && !users.contains(id))
        {
            users.push(*id);
        }
        let names = pages.names(db, scope, &users).await?;
        let results = pages
            .users
            .search_staff(db, scope, crate::MANAGE, &self.colleague_query)
            .await?;
        let mut body = render(
            MultiSelect::new(format!("{prefix}-guests"), "colleagues")
                .label("Colleagues")
                .server_search("colleague_search", "colleague_pick", "colleague_remove")
                .query(&self.colleague_query)
                .selected(
                    users[..selected]
                        .iter()
                        .map(|id| Choice::new(names[id].clone(), id.to_string()))
                        .collect(),
                )
                .results(
                    results
                        .into_iter()
                        .filter(|r| r.id != scope.user() && !users.contains(&r.id))
                        .map(|r| Choice::new(r.name, r.id.to_string()))
                        .collect(),
                )
                .wrap_chips(),
        )?;
        if !planned || users.is_empty() {
            return Ok(body);
        }
        let (Ok(Some(start)), Ok(Some(end))) = (
            self.clock.parse(self.value("starts_at")),
            self.clock.parse(self.value("ends_at")),
        ) else {
            return Ok(body);
        };
        let check = availability::planned(
            pages,
            db,
            scope,
            self.value("company_id"),
            (start, end),
            &users,
        )
        .await;
        match check {
            Ok(check) => {
                for (user, diary) in check {
                    let mut who = if self.assignee.as_ref().is_some_and(|(id, _)| *id == user) {
                        Html::text("Assignee · ")
                    } else {
                        Html::EMPTY
                    };
                    who.push(&Html::text(&names[&user]));
                    who.push(&Html::text(" "));
                    who.push(&availability::show(
                        &self.clock,
                        &format!("{prefix}-{user}"),
                        &diary,
                    )?);
                    body.push(&render(Cluster { parts: vec![who] })?);
                }
            }
            Err(Error::Forbidden) => (),
            Err(Error::Invalid) => {
                body.push(&Html::text("Check that each guest has an active account."))
            }
            Err(error) => return Err(error),
        }
        Ok(body)
    }
}
