//! A table's columns as PostgreSQL's catalog knows them. Every identifier put
//! in a statement comes from here and is quoted; request text only ever picks
//! one of these columns by name or binds as a parameter.
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use bilibi_ui::flex_table::ColumnType;
use std::collections::HashMap;
use tokio_postgres::{types::ToSql, GenericClient};

/// The most of one text value a cell carries.
const CELL_CHARS: usize = 300;
pub(crate) const TENANT: &str = "tenant_id";

pub(crate) struct Schema {
    qualified: String,
    pub columns: Vec<Stored>,
}

pub(crate) struct Stored {
    pub name: String,
    /// The exact type, for casting bound keys back to it.
    data_type: String,
    nullable: bool,
    /// The base type's short name (`int8`, `timestamptz`, `jsonb`).
    base: String,
    array: bool,
    /// The type is a list of codes: a CHECK names its values, or it is an enum.
    pub coded: bool,
    /// The table and column its foreign key names, the tenant aside.
    pub target: Option<(String, String)>,
}

impl Stored {
    /// How a cell reads the column, `None` for a structured or binary value.
    pub fn ty(&self) -> Option<ColumnType> {
        if self.array {
            return matches!(
                self.base.as_str(),
                "int2" | "int4" | "int8" | "text" | "varchar" | "uuid"
            )
            .then_some(ColumnType::String);
        }
        Some(match self.base.as_str() {
            "int2" | "int4" | "int8" => ColumnType::Integer,
            "numeric" => ColumnType::Decimal,
            "float4" | "float8" => ColumnType::Float,
            "bool" => ColumnType::Boolean,
            "date" => ColumnType::Date,
            "timestamptz" | "timestamp" => ColumnType::Datetime,
            "text" | "varchar" | "bpchar" | "name" | "citext" if self.coded => ColumnType::Enum,
            "text" | "varchar" | "bpchar" | "name" | "citext" | "uuid" | "inet" | "cidr"
            | "macaddr" | "time" | "timetz" | "interval" => ColumnType::String,
            _ if self.coded => ColumnType::Enum,
            _ => return None,
        })
    }
    fn expression(&self) -> String {
        let column = format!("t.{}", quote(&self.name));
        match self.ty() {
            _ if self.array => {
                format!("to_jsonb(left(array_to_string({column}, ', '), {CELL_CHARS}))")
            }
            Some(
                ColumnType::Integer
                | ColumnType::Boolean
                | ColumnType::Float
                | ColumnType::Date
                | ColumnType::Datetime,
            ) => {
                format!("to_jsonb({column})")
            }
            // A decimal through JSON would lose its scale.
            _ => format!("to_jsonb(left({column}::text, {CELL_CHARS}))"),
        }
    }
}

pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The table of that exact name in the application schema, or `None`.
pub(crate) async fn read(client: &impl GenericClient, table: &str) -> Result<Option<Schema>> {
    let rows = client
        .query(
            "SELECT n.nspname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), \
              b.typname::text, t.typcategory = 'A', \
              b.typtype = 'e' OR EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'c' \
                AND k.conkey = ARRAY[a.attnum] AND pg_get_constraintdef(k.oid) LIKE '%= ANY (%'), \
              f.target, f.target_column, NOT a.attnotnull \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_type t ON t.oid = a.atttypid \
             JOIN pg_type b ON b.oid = CASE WHEN t.typtype = 'd' THEN t.typbasetype \
               WHEN t.typcategory = 'A' THEN t.typelem ELSE t.oid END \
             LEFT JOIN LATERAL (SELECT r.relname::text AS target, ra.attname::text AS target_column \
               FROM pg_constraint k JOIN pg_class r ON r.oid = k.confrelid \
               CROSS JOIN LATERAL unnest(k.conkey, k.confkey) AS p(own, other) \
               JOIN pg_attribute ra ON ra.attrelid = r.oid AND ra.attnum = p.other \
               WHERE k.conrelid = c.oid AND k.contype = 'f' AND p.own = a.attnum AND r.relnamespace = n.oid \
                 AND NOT EXISTS (SELECT 1 FROM unnest(k.conkey) AS o(n) JOIN pg_attribute oa \
                   ON oa.attrelid = c.oid AND oa.attnum = o.n WHERE o.n <> a.attnum AND oa.attname <> 'tenant_id') \
               ORDER BY array_length(k.conkey, 1) DESC, k.conname LIMIT 1) f ON a.attname <> 'tenant_id' \
             WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') AND c.relname = $1 \
             ORDER BY a.attnum",
            &[&table],
        )
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(Schema {
        qualified: format!("{}.{}", quote(first.get(0)), quote(table)),
        columns: rows
            .iter()
            .map(|row| Stored {
                name: row.get(1),
                data_type: row.get(2),
                base: row.get(3),
                array: row.get(4),
                coded: row.get(5),
                target: row.get::<_, Option<String>>(6).zip(row.get(7)),
                nullable: row.get(8),
            })
            .collect(),
    }))
}

impl Schema {
    pub fn column(&self, name: &str) -> Option<&Stored> {
        self.columns.iter().find(|column| column.name == name)
    }

    /// The wanted columns of the rows the page shows, each with its key.
    /// `tenant` binds the reader's tenant; only a declared unscoped table goes
    /// without it. `shared` names the boolean that gives a row to every tenant.
    pub async fn rows(
        &self,
        client: &impl GenericClient,
        tenant: Option<i64>,
        shared: Option<&str>,
        key: &[&Stored],
        wanted: &[&Stored],
        keys: &[String],
    ) -> Result<Vec<(String, Vec<serde_json::Value>)>> {
        let texts: Vec<String> = key
            .iter()
            .map(|part| format!("coalesce(t.{}::text, '')", quote(&part.name)))
            .collect();
        let mut sql = format!("SELECT concat_ws(E'\\x1f', {})", texts.join(", "));
        for column in wanted {
            sql.push_str(", ");
            sql.push_str(&column.expression());
        }
        if let [only] = key {
            sql.push_str(&format!(
                " FROM {} t WHERE t.{} = ANY($1::text[]::{}[])",
                self.qualified,
                quote(&only.name),
                only.data_type
            ));
        } else {
            let parts: Vec<String> = key
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    let (name, data_type) = (quote(&part.name), &part.data_type);
                    let value = format!("split_part(k, E'\\x1f', {})", index + 1);
                    if part.nullable {
                        format!("t.{name} IS NOT DISTINCT FROM nullif({value}, '')::{data_type}")
                    } else {
                        format!("t.{name} = {value}::{data_type}")
                    }
                })
                .collect();
            sql.push_str(&format!(
                " FROM unnest($1::text[]) AS keys(k) JOIN {} t ON {} WHERE true",
                self.qualified,
                parts.join(" AND ")
            ));
        }
        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&keys];
        if let Some(tenant) = &tenant {
            let own = format!("t.{} = $2", quote(TENANT));
            match shared {
                Some(shared) => sql.push_str(&format!(" AND ({own} OR t.{})", quote(shared))),
                None => sql.push_str(&format!(" AND {own}")),
            }
            params.push(tenant);
        }
        Ok(client
            .query(&sql, &params)
            .await?
            .iter()
            .map(|row| {
                let values = (0..wanted.len())
                    .map(|index| {
                        row.get::<_, Option<serde_json::Value>>(index + 1)
                            .unwrap_or_default()
                    })
                    .collect();
                (row.get(0), values)
            })
            .collect())
    }

    /// One column as the record's name, under the tenant predicate.
    pub async fn names(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        key: &str,
        name: &str,
        keys: &[String],
    ) -> Result<HashMap<String, String>> {
        let (Some(key), Some(name)) = (self.column(key), self.column(name)) else {
            return Err(bilibi_database::Error::Internal);
        };
        let tenant = self.column(TENANT).map(|_| scope.tenant());
        Ok(self
            .rows(client, tenant, None, &[key], &[name], keys)
            .await?
            .into_iter()
            .filter_map(|(key, values)| {
                Some((key, values.first()?.as_str()?.to_owned())).filter(|(_, n)| !n.is_empty())
            })
            .collect())
    }
}
