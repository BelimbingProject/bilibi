//! Phone-table specimens for [`FlexTable::phone_table`]: a 3-column trial
//! balance that fits 360 px and 390 px without sideways scrolling, and a
//! 7-column aged receivables table whose first column freezes while the ageing
//! buckets swipe sideways. Phone cards with row actions in a column and with a
//! related-record pill sit here too.
use crate::flex_table::{Cell, ColumnType, FlexColumn, FlexRow, FlexTable};
use crate::{Html, RecordLink};

fn named_link(kind: &str, id: &str, href: &str, name: &str, code: &str) -> askama::Result<Html> {
    let body = Html::raw(format!(
        "<span class=\"line-clamp-2\">{}</span><span class=\"block text-xs font-normal tabular-nums text-ink-muted\">{}</span>",
        Html::text(name),
        Html::text(code),
    ));
    Html::render(&RecordLink {
        workspace: false,
        kind,
        record_id: id,
        href,
        class: "font-medium text-ink-strong hover:underline",
        body,
    })
}

/// Three-column Trial Balance (`Account | Debit | Credit`) with long account
/// names, muted account codes, 8-digit figures, tappable links, and a sticky
/// `Total` row.
pub(crate) fn trial_balance(id: &str, event: &str, framed: bool) -> askama::Result<Html> {
    let columns = vec![
        FlexColumn::new("account", "account", "Account")
            .fixed()
            .unsortable(),
        FlexColumn::new("debit", "debit", "Debit")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("credit", "credit", "Credit")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
    ];
    let entries = [
        ("1010", "Cash at bank", "12,345,678.90", ""),
        ("1100", "Trade receivables", "4,892,410.50", ""),
        (
            "1210",
            "Raw materials and work in progress inventory",
            "2,104,880.00",
            "",
        ),
        (
            "1310",
            "Prepaid insurance and annual software licences",
            "184,500.00",
            "",
        ),
        (
            "1400",
            "Plant, machinery and factory equipment",
            "18,650,000.00",
            "",
        ),
        (
            "1410",
            "Accumulated depreciation for plant, machinery and factory equipment",
            "",
            "6,420,150.00",
        ),
        ("2010", "Trade payables", "", "3,918,740.25"),
        (
            "2110",
            "Accrued payroll and statutory contributions",
            "",
            "742,300.00",
        ),
        ("2200", "Deferred subscription revenue", "", "1,560,000.00"),
        (
            "2500",
            "Long-term equipment finance facility",
            "",
            "8,250,000.00",
        ),
        ("3000", "Share capital", "", "10,000,000.00"),
        ("3100", "Retained earnings", "", "5,422,069.15"),
        (
            "4000",
            "Product and recurring service revenue",
            "",
            "19,845,200.00",
        ),
        (
            "5000",
            "Cost of goods sold and freight inbound",
            "11,234,900.00",
            "",
        ),
        (
            "6100",
            "Salaries, wages and employer contributions",
            "4,920,450.00",
            "",
        ),
        (
            "6200",
            "Office rent, utilities and building maintenance",
            "1,825,640.00",
            "",
        ),
    ];
    let mut rows = Vec::with_capacity(entries.len() + 1);
    for (code, name, debit, credit) in entries {
        let href = format!("#{id}-{code}");
        let link = named_link("example/account", code, &href, name, code)?;
        rows.push(
            FlexRow::new(code)
                .slot("account", link)
                .cell("debit", Cell::text(debit))
                .cell("credit", Cell::text(credit)),
        );
    }
    rows.push(
        FlexRow::new("total")
            .total()
            .cell("account", Cell::text("Total"))
            .cell("debit", Cell::text("56,158,459.40"))
            .cell("credit", Cell::text("56,158,459.40")),
    );
    let mut table = FlexTable::new(id, columns, rows).phone_table();
    table.event = event;
    table.framed = framed;
    table.caption = "Trial balance figures";
    Html::render(&table)
}

/// Seven-column Aged Receivables table (`Customer | Total | Current | 1–30 d |
/// 31–60 d | 61–90 d | 90+ d`) with frozen first column, sideways swipe cue,
/// long customer names, 8-digit amounts, and a sticky `Total` row.
pub(crate) fn aged_receivables(id: &str, event: &str, framed: bool) -> askama::Result<Html> {
    let columns = vec![
        FlexColumn::new("customer", "customer", "Customer")
            .fixed()
            .unsortable(),
        FlexColumn::new("total", "total", "Total")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("current", "current", "Current")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("d1_30", "d1_30", "1–30 d")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("d31_60", "d31_60", "31–60 d")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("d61_90", "d61_90", "61–90 d")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
        FlexColumn::new("d90_plus", "d90_plus", "90+ d")
            .typed(ColumnType::Decimal)
            .right()
            .unsortable(),
    ];
    let entries = [
        (
            "CUST-0104",
            "Peninsular Precision Engineering Sdn Bhd",
            "12,345,678.90",
            "7,210,400.00",
            "3,185,278.90",
            "1,420,000.00",
            "380,000.00",
            "150,000.00",
        ),
        (
            "CUST-0118",
            "Straits Cold Chain Logistics and Warehousing",
            "3,650,750.00",
            "2,450,000.00",
            "890,500.00",
            "310,250.00",
            "",
            "",
        ),
        (
            "CUST-0142",
            "Northern Polymer Packaging Industries",
            "2,172,620.50",
            "1,180,320.50",
            "640,000.00",
            "215,400.00",
            "94,100.00",
            "42,800.00",
        ),
        (
            "CUST-0155",
            "Harbour Marine Supply Co",
            "1,055,450.00",
            "845,000.00",
            "210,450.00",
            "",
            "",
            "",
        ),
        (
            "CUST-0179",
            "Klang Valley Hospital Supplies and Diagnostics",
            "2,663,500.00",
            "1,920,100.00",
            "530,800.00",
            "128,900.00",
            "64,200.00",
            "19,500.00",
        ),
        (
            "CUST-0193",
            "Eastern Timber and Joinery Works",
            "769,400.00",
            "410,000.00",
            "195,200.00",
            "88,000.00",
            "45,000.00",
            "31,200.00",
        ),
        (
            "CUST-0208",
            "Batu Pahat Automated Components",
            "817,500.00",
            "675,500.00",
            "142,000.00",
            "",
            "",
            "",
        ),
        (
            "CUST-0221",
            "Sabah Regional Agro Distribution Group",
            "1,123,800.00",
            "520,800.00",
            "308,100.00",
            "164,500.00",
            "72,000.00",
            "58,400.00",
        ),
        (
            "CUST-0244",
            "Meridian Commercial Interiors",
            "454,600.00",
            "312,000.00",
            "98,400.00",
            "44,200.00",
            "",
            "",
        ),
        (
            "CUST-0260",
            "Southern Solar and Electrical Contractors",
            "1,470,300.00",
            "934,200.00",
            "412,600.00",
            "95,000.00",
            "28,500.00",
            "",
        ),
    ];
    let mut rows = Vec::with_capacity(entries.len() + 1);
    for (code, name, total, current, d1_30, d31_60, d61_90, d90_plus) in entries {
        let href = format!("#{id}-{code}");
        let link = named_link("example/customer", code, &href, name, code)?;
        rows.push(
            FlexRow::new(code)
                .slot("customer", link)
                .cell("total", Cell::text(total))
                .cell("current", Cell::text(current))
                .cell("d1_30", Cell::text(d1_30))
                .cell("d31_60", Cell::text(d31_60))
                .cell("d61_90", Cell::text(d61_90))
                .cell("d90_plus", Cell::text(d90_plus)),
        );
    }
    rows.push(
        FlexRow::new("total")
            .total()
            .cell("customer", Cell::text("Total"))
            .cell("total", Cell::text("26,523,599.40"))
            .cell("current", Cell::text("16,458,320.50"))
            .cell("d1_30", Cell::text("6,613,328.90"))
            .cell("d31_60", Cell::text("2,466,250.00"))
            .cell("d61_90", Cell::text("683,800.00"))
            .cell("d90_plus", Cell::text("301,900.00")),
    );
    let mut table = FlexTable::new(id, columns, rows).phone_table();
    table.event = event;
    table.framed = framed;
    table.caption = "Aged receivables figures";
    Html::render(&table)
}

/// Specimen 5-column table with no `phone_columns` declaration whose last
/// ordinary column holds row forms and buttons, proving phone cards keep those
/// controls on the bottom row while hiding empty decided rows.
pub(crate) fn column_actions(id: &str, event: &str, framed: bool) -> askama::Result<Html> {
    let columns = vec![
        FlexColumn::new("employee", "employee", "Employee").unsortable(),
        FlexColumn::new("event", "event", "Event").unsortable(),
        FlexColumn::new("reason", "reason", "Reason").unsortable(),
        FlexColumn::new("status", "status", "Status").unsortable(),
        FlexColumn::new("actions", "actions", "Actions").unsortable(),
    ];
    let mut form_actions = Html::render(&crate::Button {
        id: &format!("{id}-approve-1"),
        button_type: "submit",
        variant: crate::ButtonVariant::Primary,
        body: Html::text("Approve"),
        ..crate::Button::default()
    })?;
    form_actions.push(&Html::render(&crate::Button {
        id: &format!("{id}-reject-1"),
        button_type: "button",
        variant: crate::ButtonVariant::Danger,
        body: Html::text("Reject"),
        ..crate::Button::default()
    })?);
    let decision_form = Html::render(&crate::Form {
        id: &format!("{id}-form-1"),
        event: "decide",
        body: Html::render(
            &crate::Field::named("note")
                .id(format!("{id}-note-1"))
                .label("Decision note")
                .placeholder("Optional note"),
        )?,
        actions: form_actions,
        ..crate::Form::default()
    })?;
    let link_and_button = Html::render(&crate::Cluster {
        parts: vec![
            Html::render(&crate::Button {
                id: &format!("{id}-open-2"),
                href: "#sample-notice-48",
                body: Html::text("Open notice"),
                ..crate::Button::default()
            })?,
            Html::render(&crate::Button {
                id: &format!("{id}-cancel-2"),
                button_type: "button",
                body: Html::text("Cancel"),
                ..crate::Button::default()
            })?,
        ],
    })?;
    let rows = vec![
        FlexRow::new("1")
            .cell("employee", Cell::text("Amina Lim"))
            .cell("event", Cell::text("Clock in · 08:42"))
            .cell("reason", Cell::text("Missed badge scan at gate"))
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Warning, "Pending"),
            )
            .slot("actions", decision_form),
        FlexRow::new("2")
            .cell("employee", Cell::text("Daniel Tan"))
            .cell("event", Cell::text("Delivery notice #48"))
            .cell("reason", Cell::text("Partial shipment"))
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Warning, "Open"),
            )
            .slot("actions", link_and_button),
        FlexRow::new("3")
            .cell("employee", Cell::text("Siti Rahman"))
            .cell("event", Cell::text("Clock out · 17:35"))
            .cell("reason", Cell::text("Clinic visit"))
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Success, "Approved"),
            )
            .slot("actions", Html::text("—")),
    ];
    let mut table = FlexTable::new(id, columns, rows);
    table.event = event;
    table.framed = framed;
    table.caption = "Requests with column actions";
    Html::render(&table)
}

/// Phone cards holding a related-record pill or multiple links.
/// - Row 1: own link in Subject and Number, plus a Customer pill (only the
///   Customer pill opens the customer; Subject and Number open the case).
/// - Row 2: no own link, one Customer pill (the whole card taps as it).
/// - Row 3: no own link, two pills (Subject and Customer; the card taps as the
///   first pill, and Customer opens only from its own cell).
/// - Row 4: pill in Subject, own link in Number (the card taps as Number, and
///   the Subject pill opens only from its 44 px cell).
pub(crate) fn related_pills(id: &str, event: &str, framed: bool) -> askama::Result<Html> {
    let columns = vec![
        FlexColumn::new("subject", "subject", "Subject").unsortable(),
        FlexColumn::new("status", "status", "Status").unsortable(),
        FlexColumn::new("number", "number", "Number").unsortable(),
        FlexColumn::new("customer", "customer", "Customer").unsortable(),
    ];
    let pill = |row: &str, kind: &str, target: &str, name: &str| {
        Html::render(&crate::RelatedRecord::new(
            format!("{id}-{row}-{kind}"),
            "core/company",
            target,
            crate::RecordState::Named {
                label: name.into(),
                href: Some(format!("#{id}-{kind}-{target}")),
            },
        ))
    };
    let rows = vec![
        FlexRow::new("1")
            .slot(
                "subject",
                Html::render(&RecordLink {
                    workspace: false,
                    kind: "sample",
                    record_id: "1042",
                    href: &format!("#{id}-case-1042"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text("Delivery arrived damaged"),
                })?,
            )
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Warning, "Open"),
            )
            .slot(
                "number",
                Html::render(&RecordLink {
                    workspace: false,
                    kind: "sample",
                    record_id: "1042",
                    href: &format!("#{id}-case-1042"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text("CS-1042"),
                })?,
            )
            .slot("customer", pill("1", "customer", "7", "Acme Holdings")?),
        FlexRow::new("2")
            .cell("subject", Cell::text("Call taken at reception"))
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Success, "Closed"),
            )
            .cell("number", Cell::text("CL-88"))
            .slot("customer", pill("2", "customer", "9", "Nusantara Trading")?),
        FlexRow::new("3")
            .slot("subject", pill("3", "contact", "12", "Lee Mei Ling")?)
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Neutral, "Ended"),
            )
            .cell("number", Cell::text("AT-14"))
            .slot("customer", pill("3", "call", "44", "Call 44")?),
        FlexRow::new("4")
            .slot("subject", pill("4", "contact", "15", "Siti Rahman")?)
            .slot(
                "status",
                crate::status_badge(crate::BadgeKind::Warning, "Active"),
            )
            .slot(
                "number",
                Html::render(&RecordLink {
                    workspace: false,
                    kind: "sample",
                    record_id: "1088",
                    href: &format!("#{id}-case-1088"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text("CS-1088"),
                })?,
            )
            .cell("customer", Cell::text("—")),
    ];
    let mut table = FlexTable::new(id, columns, rows)
        .phone_columns(&["subject", "status", "number", "customer"]);
    table.event = event;
    table.framed = framed;
    table.caption = "Cases with a customer";
    Html::render(&table)
}
