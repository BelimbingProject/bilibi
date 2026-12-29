use crate::{like_contains, Result};
use tokio_postgres::{types::ToSql, GenericClient, Row};

/// The most rows one [`ListRead`] answers with.
const MOST_ROWS: i64 = 1_000;
/// The longest search text it looks for, in characters.
const LONGEST_SEARCH: usize = 255;

/// One page of a list and the number of rows that match, read from one
/// statement text, so the count and the page never disagree. Every value is
/// bound; the texts here are written in code, never built from a request.
pub struct ListRead<'a> {
    /// The tables and joins, as after `FROM`.
    pub from: &'a str,
    /// The condition every listed row meets, with the tenant predicate. Its
    /// values are `$1` to `$n`, in the order of `params`.
    pub filter: &'a str,
    pub params: &'a [&'a (dyn ToSql + Sync)],
    /// The text expressions the search box matches, anywhere and in any case.
    pub search: &'a [&'a str],
    /// The sortable columns as `(column id, expression)`. The first is the
    /// order of a list that names none, or one not listed here.
    pub sort: &'a [(&'a str, &'a str)],
    /// The unique order that ends every sort, such as `p.id`, so a row is on
    /// one page only.
    pub tie: &'a str,
}

/// What the person or agent asked to see.
#[derive(Clone, Copy, Debug)]
pub struct ListWindow<'a> {
    pub search: &'a str,
    pub sort: &'a str,
    pub descending: bool,
    pub limit: i64,
    pub offset: i64,
}

impl ListRead<'_> {
    /// The rows of `window`, selecting `columns`, and how many rows match in
    /// all. A window past the end has no rows; `ListState::load` moves a page
    /// back to the last one.
    pub async fn page(
        &self,
        client: &(impl GenericClient + Sync),
        columns: &str,
        window: ListWindow<'_>,
    ) -> Result<(Vec<Row>, i64)> {
        let needle: String = window.search.trim().chars().take(LONGEST_SEARCH).collect();
        let pattern = like_contains(&needle);
        let mut params = self.params.to_vec();
        let mut matching = format!("FROM {} WHERE ({})", self.from, self.filter);
        if !needle.is_empty() && !self.search.is_empty() {
            params.push(&pattern);
            let at = params.len();
            let any: Vec<_> = self
                .search
                .iter()
                .map(|expression| format!("{expression} ILIKE ${at}"))
                .collect();
            matching = format!("{matching} AND ({})", any.join(" OR "));
        }
        let total: i64 = client
            .query_one(&format!("SELECT count(*) {matching}"), &params)
            .await?
            .try_get(0)?;
        let offset = window.offset.max(0);
        if offset >= total {
            return Ok((Vec::new(), total));
        }
        let sorted = self
            .sort
            .iter()
            .find(|(id, _)| *id == window.sort)
            .or_else(|| self.sort.first());
        let direction = if window.descending { "DESC" } else { "ASC" };
        let order = match sorted {
            Some((_, expression)) => format!("{expression} {direction} NULLS LAST, {}", self.tie),
            None => self.tie.to_owned(),
        };
        let limit = window.limit.clamp(1, MOST_ROWS);
        params.push(&limit);
        params.push(&offset);
        let rows = client
            .query(
                &format!(
                    "SELECT {columns} {matching} ORDER BY {order} LIMIT ${} OFFSET ${}",
                    params.len() - 1,
                    params.len()
                ),
                &params,
            )
            .await?;
        Ok((rows, total))
    }
}
