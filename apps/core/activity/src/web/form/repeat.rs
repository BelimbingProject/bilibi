//! Recurrence controls inside the activity create dialog.
use super::{Dialog, DAYS, FORM};
use crate::web::render;
use bilibi_database::Result;
use bilibi_ui::{choices, Field, Html, InputKind, MultiSelect};

impl Dialog {
    /// How it repeats: the frequency, how far apart, the weekly days, when
    /// it ends and whether only working days count.
    pub(super) fn repeat_fields(
        &self,
        words: &bilibi_grid::RecordWords,
        prefix: &str,
    ) -> Result<Html> {
        let mut out = render(
            self.field(words, prefix, "repeat", "Repeats")
                .kind(InputKind::Select)
                .options(choices(&[
                    ("Does not repeat", "none"),
                    ("Daily", "daily"),
                    ("Weekly", "weekly"),
                    ("Monthly", "monthly"),
                ])),
        )?;
        if !self.repeats() {
            return Ok(out);
        }
        let unit = match self.value("repeat") {
            "daily" => "days",
            "weekly" => "weeks",
            _ => "months",
        };
        out.push(&render(
            self.field(words, prefix, "repeat_every", "Every")
                .kind(InputKind::Number)
                .attr("min", "1")
                .attr("max", "99")
                .hint(format!("How many {unit} apart.")),
        )?);
        if self.value("repeat") == "weekly" {
            out.push(&render(
                MultiSelect::new(format!("{prefix}-repeat-days"), DAYS)
                    .label("On")
                    .values(self.days.clone())
                    .options(choices(
                        &crate::WEEKDAYS
                            .iter()
                            .map(|(_, code, label)| (*label, *code))
                            .collect::<Vec<_>>(),
                    ))
                    .wrap_chips()
                    .hint("None chosen: the day it starts on."),
            )?);
        }
        out.push(&render(
            self.field(words, prefix, "repeat_end", "Ends")
                .kind(InputKind::Select)
                .options(choices(&[
                    ("After a number of times", "count"),
                    ("On a date", "until"),
                ])),
        )?);
        if self.value("repeat_end") == "until" {
            out.push(&render(
                self.field(words, prefix, "repeat_until", "Last date")
                    .kind(InputKind::Date)
                    .required(),
            )?);
        } else {
            out.push(&render(
                self.field(words, prefix, "repeat_count", "Times")
                    .kind(InputKind::Number)
                    .attr("min", "1")
                    .attr("max", &crate::MAX_OCCURRENCES.to_string())
                    .required(),
            )?);
        }
        out.push(&render(
            Field::in_form(FORM, "repeat_working")
                .id(format!("{prefix}-repeat-working"))
                .label("Working days only")
                .kind(InputKind::Switch)
                .value(if self.value("repeat_working") == "true" {
                    "true"
                } else {
                    "false"
                })
                .hint("Skips rest days, days off and holidays in the company work calendar."),
        )?);
        Ok(out)
    }
}
