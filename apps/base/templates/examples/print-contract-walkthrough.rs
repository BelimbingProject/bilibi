//! Synthetic owner for the print compiler and boot checks. Never linked into the app.
use bilibi_module_registry::{Catalog, Consumer, Contribution, Layer, Module, Provenance};
use bilibi_templates::{
    Origin, PrintContract, PrintDefault, PrintFacts, PrintField, PrintKind, PrintValue,
    PRINT_CATALOGUE,
};
use rust_decimal::Decimal;

const KEY: &str = "base.templates.work_sheet";
const EN: &str = r#"{"blocks":[
    {"type":"heading","text":"Work sheet"},
    {"type":"field","field":"reference"},
    {"type":"field","field":"due","label":"Due"},
    {"type":"if_present","field":"address","blocks":[
        {"type":"field","field":"address","label":"Address"}
    ]},
    {"type":"table","rows":"lines","columns":[
        {"field":"description"},
        {"field":"quantity"},
        {"field":"price","heading":"Price"},
        {"field":"total","heading":"Total"},
        {"field":"wording","heading":"As printed","numeric":true}
    ]}
]}"#;
const MS: &str = r#"{"blocks":[
    {"type":"heading","text":"Lembaran kerja"},
    {"type":"field","field":"reference"},
    {"type":"field","field":"due","label":"Tarikh akhir"},
    {"type":"table","rows":"lines","columns":[
        {"field":"description"},
        {"field":"quantity"}
    ]}
]}"#;

const COLUMNS: &[PrintField] = &[
    PrintField {
        id: "description",
        labels: &[("en", "Description"), ("ms", "Perihal")],
        kind: PrintKind::Text,
        optional: false,
        required_output: true,
        sample: PrintValue::Text("Sample <material>\r\nHandle & store"),
    },
    PrintField {
        id: "quantity",
        labels: &[("en", "Quantity"), ("ms", "Kuantiti")],
        kind: PrintKind::Integer,
        optional: false,
        required_output: true,
        sample: PrintValue::Integer(2),
    },
    PrintField {
        id: "price",
        labels: &[],
        kind: PrintKind::Money,
        optional: true,
        required_output: false,
        sample: money(Decimal::from_parts(125, 0, 0, false, 4), "MYR", 2),
    },
    PrintField {
        id: "total",
        labels: &[],
        kind: PrintKind::Money,
        optional: true,
        required_output: false,
        sample: money(Decimal::from_parts(1250, 0, 0, false, 0), "MYR", 2),
    },
    PrintField {
        id: "wording",
        labels: &[],
        kind: PrintKind::Text,
        optional: true,
        required_output: false,
        sample: PrintValue::Text("RM 1,250.00 only"),
    },
];
const SAMPLE_ROW: PrintFacts<'static> = &[
    ("description", COLUMNS[0].sample),
    ("quantity", COLUMNS[1].sample),
    ("price", COLUMNS[2].sample),
    ("total", COLUMNS[3].sample),
    ("wording", COLUMNS[4].sample),
];

const fn money(amount: Decimal, currency: &str, places: u32) -> PrintValue<'_> {
    PrintValue::Money {
        amount,
        currency,
        places,
    }
}

const STATES: &[&str] = &["issued"];
const DEFAULTS: &[PrintDefault] = &[
    PrintDefault {
        language: "en",
        version: "1",
        layout: EN,
    },
    PrintDefault {
        language: "ms",
        version: "2",
        layout: MS,
    },
];
static CONTRACT: PrintContract = PrintContract {
    key: KEY,
    label: "Work sheet",
    version: "1",
    states: STATES,
    fields: &[
        PrintField {
            id: "reference",
            labels: &[("en", "Reference"), ("ms", "Rujukan")],
            kind: PrintKind::Text,
            optional: false,
            required_output: true,
            sample: PrintValue::Text("WS-1"),
        },
        PrintField {
            id: "due",
            labels: &[],
            kind: PrintKind::Date,
            optional: true,
            required_output: false,
            sample: PrintValue::Date(jiff::civil::date(2026, 5, 20)),
        },
        PrintField {
            id: "address",
            labels: &[],
            kind: PrintKind::Address,
            optional: true,
            required_output: false,
            sample: PrintValue::Address(&[
                "Sample <building>\rFloor 2\r\nEast wing\nReception",
                "Sample city",
            ]),
        },
        PrintField {
            id: "lines",
            labels: &[],
            kind: PrintKind::Rows(COLUMNS),
            optional: false,
            required_output: true,
            sample: PrintValue::Rows(&[SAMPLE_ROW, SAMPLE_ROW]),
        },
    ],
    base_language: "en",
    defaults: DEFAULTS,
};

inventory::submit! { Contribution::new(
    PRINT_CATALOGUE,
    KEY,
    Provenance { module: "base/templates", source: file!(), line: line!() },
    &CONTRACT,
) }

// An independent catalogue lets us prove boot rejection without installing invalid declarations.
const INVALID_MODULE: &str = "base/invalid_print_proof";
const INVALID_KEY: &str = "base.invalid_print_proof.work_sheet";
static INVALID: PrintContract = PrintContract {
    key: INVALID_KEY,
    defaults: &[PrintDefault {
        language: "en",
        version: "1",
        layout: r#"{"blocks":[{"type":"field","field":"undeclared","label":"Unknown"}]}"#,
    }],
    ..CONTRACT
};
static PROOF_MODULE: Module = Module {
    id: INVALID_MODULE,
    layer: Layer::Base,
    dependencies: &["base/templates"],
    migrations: &[],
    services: &[],
};

static INVALID_ENTRY: Contribution = Contribution::new(
    PRINT_CATALOGUE,
    INVALID_KEY,
    Provenance {
        module: INVALID_MODULE,
        source: file!(),
        line: line!(),
    },
    &INVALID,
);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let modules = bilibi_module_registry::discover()?;
    let mut with_invalid = modules.clone();
    with_invalid.push(&PROOF_MODULE);
    let consumers = inventory::iter::<Consumer>.into_iter().collect();
    let mut contributions: Vec<_> = inventory::iter::<Contribution>.into_iter().collect();
    contributions.push(&INVALID_ENTRY);
    assert!(Catalog::build(&with_invalid, consumers, contributions)
        .err()
        .is_some_and(|error| error.to_string().contains("undeclared")));
    let catalogue = Catalog::discover(&modules)?;
    let contract = catalogue
        .entries::<PrintContract>(PRINT_CATALOGUE)?
        .iter()
        .find(|entry| entry.id == KEY)
        .expect("the sample contract was registered")
        .get::<PrintContract>()?;

    let malay = contract.packaged("ms-MY", Some("en"))?;
    assert_eq!(malay.language, "ms");
    assert_eq!(
        malay.origin,
        Origin::Packaged {
            version: "2".to_owned()
        }
    );
    assert_eq!(contract.packaged("de-DE", Some("ms"))?.language, "ms");
    assert_eq!(contract.packaged("de-DE", None)?.language, "en");

    let malay_preview = contract
        .compile(&malay.language, &malay.layout)?
        .preview()?;
    assert!(malay_preview.contains("<dt>Rujukan</dt>"));
    assert!(malay_preview.contains(">Perihal</th>") && malay_preview.contains(">Kuantiti</th>"));
    // A date reads as people write it, in the language of the layout.
    assert!(malay_preview.contains("<dd>20 Mei 2026</dd>"));
    let malay_layout = contract.compile(&malay.language, &malay.layout)?;
    let issued: jiff::Timestamp = "2026-12-01T09:05:00Z".parse()?;
    assert_eq!(malay_layout.utc(issued), "1 Dis 2026, 09:05 UTC");
    assert!(contract.compile("de", EN).is_err());
    for (key, replacement) in [
        (
            r#""field":"reference""#,
            r#""field":"reference","label":"Quantity""#,
        ),
        (
            r#""field":"quantity""#,
            r#""field":"quantity","heading":"Reference""#,
        ),
    ] {
        assert!(contract
            .compile("en", &EN.replace(key, replacement))
            .is_err());
    }

    let layout = contract.compile("en", EN)?;
    let preview = layout.preview()?;
    assert!(preview.contains("<dd>20 May 2026</dd>"));
    assert_eq!(layout.date(jiff::civil::date(2026, 9, 6)), "6 Sep 2026");
    assert_eq!(layout.utc(issued), "1 Dec 2026, 09:05 UTC");
    assert!(preview
        .contains("Sample &lt;building&gt;<br>Floor 2<br>East wing<br>Reception<br>Sample city"));
    assert!(preview.contains("<td>Sample &lt;material&gt;<br>Handle &amp; store</td>"));
    // A unit price keeps its digits, and an amount is padded and grouped.
    assert!(preview.contains(">MYR 0.0125</td>") && preview.contains(">MYR 1,250.00</td>"));
    // Number columns align right, and so does text the owner already worded.
    assert!(preview.contains(r#"<th scope="col" class="numeric">Quantity</th>"#));
    assert!(preview.contains(r#"<td class="numeric">2</td>"#));
    assert!(preview.contains(r#"<td class="numeric">MYR 0.0125</td>"#));
    assert!(preview.contains(r#"<td class="numeric">MYR 1,250.00</td>"#));
    assert!(preview.contains(r#"<th scope="col" class="numeric">As printed</th>"#));
    assert!(preview.contains(r#"<td class="numeric">RM 1,250.00 only</td>"#));
    assert!(preview.contains(r#"<th scope="col">Description</th>"#));
    let plain = EN.replace(r#""numeric":true"#, r#""numeric":false"#);
    let plain_preview = contract.compile("en", &plain)?.preview()?;
    assert!(plain_preview.contains("<td>RM 1,250.00 only</td>"));
    assert!(plain_preview.contains(r#"<td class="numeric">MYR 1,250.00</td>"#));
    assert!(!plain_preview.contains(r#"class="numeric">RM 1,250.00 only</td>"#));
    // Yen has no decimals, but a figure issued with some is not rounded away.
    for (issued, shown) in [("1250", "JPY 1,250"), ("8.24", "JPY 8.24")] {
        let row: PrintFacts<'_> = &[
            SAMPLE_ROW[0],
            SAMPLE_ROW[1],
            ("total", money(issued.parse()?, "JPY", 0)),
        ];
        let reprint = layout.render(
            "issued",
            &[
                ("reference", PrintValue::Text("WS-3")),
                ("lines", PrintValue::Rows(&[row])),
            ],
        )?;
        assert!(reprint.contains(&format!(">{shown}</td>")));
    }
    let rows = vec![SAMPLE_ROW; 230];
    let values = [
        ("reference", PrintValue::Text("<script>\rWS-2")),
        ("lines", PrintValue::Rows(&rows)),
    ];
    let document = layout.render("issued", &values)?;
    assert_eq!(document.matches("<tr>").count(), rows.len() + 1);
    assert!(document.contains("<dt>Reference</dt><dd>&lt;script&gt;<br>WS-2</dd>"));
    assert!(!document.contains("<script>"));
    assert!(!document.contains("Sample &lt;building&gt;"));
    let oversized = vec![SAMPLE_ROW; 2_001];
    assert!(layout
        .render(
            "issued",
            &[values[0], ("lines", PrintValue::Rows(&oversized))]
        )
        .is_err());
    assert!(layout.render("draft", &values).is_err());
    assert!(layout.render("issued", &values[1..]).is_err());
    let invalid_rows: &[PrintFacts<'_>] = &[&[("quantity", PrintValue::Integer(1))]];
    assert_eq!(
        layout
            .render(
                "issued",
                &[values[0], ("lines", PrintValue::Rows(invalid_rows))]
            )
            .unwrap_err()
            .field,
        "lines[1].description"
    );
    let reference = r#"{"type":"field","field":"reference"}"#;
    let table = r#"{"type":"table","rows":"lines","columns":[
        {"field":"description"},
        {"field":"quantity"}
    ]}"#;
    let conditional =
        |block| format!(r#"{{"type":"if_present","field":"address","blocks":[{block}]}}"#);
    for (source, missing) in [
        (format!(r#"{{"blocks":[{table}]}}"#), "reference"),
        (format!(r#"{{"blocks":[{reference}]}}"#), "lines"),
        (
            format!(r#"{{"blocks":[{},{table}]}}"#, conditional(reference)),
            "reference",
        ),
        (
            format!(r#"{{"blocks":[{reference},{}]}}"#, conditional(table)),
            "lines",
        ),
        (
            format!(
                r#"{{"blocks":[{reference},{{"type":"table","rows":"lines","columns":[{{"field":"description"}}]}}]}}"#
            ),
            "lines.quantity",
        ),
    ] {
        assert_eq!(
            contract.compile("en", &source).err().unwrap().field,
            missing
        );
    }
    let section = format!(
        r#"{{"blocks":[{{"type":"section","heading":"Sheet","blocks":[{reference},{table}]}}]}}"#
    );
    assert!(contract.compile("en", &section).is_ok());
    assert!(contract
        .compile("en", &EN.replace("description", "unknown"))
        .is_err());
    assert!(contract
        .compile("en", &EN.replace("address", "reference"))
        .is_err());
    assert!(contract
        .compile(
            "en",
            &EN.replace("\"Work sheet\"", "\"Work sheet\",\"html\":\"<script>\"")
        )
        .is_err());
    let custom_layout = format!(
        r#"{{"paper":{{"custom":{{"width_mm":100,"height_mm":150}}}},"blocks":[{reference},{table}]}}"#
    );
    let custom = contract.compile("en", &custom_layout)?;
    assert!(custom
        .preview_document(bilibi_ui::Accent::default())?
        .html()
        .contains("data-paper=\"custom\""));
    for bad in [19, 1001] {
        let bad_layout = format!(
            r#"{{"paper":{{"custom":{{"width_mm":{bad},"height_mm":150}}}},"blocks":[{reference},{table}]}}"#
        );
        assert_eq!(
            contract.compile("en", &bad_layout).err().unwrap().field,
            "paper"
        );
    }
    let unknown_paper_field = format!(
        r#"{{"paper":{{"custom":{{"width_mm":100,"height_mm":150,"margin_mm":5}}}},"blocks":[{reference},{table}]}}"#
    );
    assert_eq!(
        contract
            .compile("en", &unknown_paper_field)
            .err()
            .unwrap()
            .field,
        "layout"
    );
    println!("Print registry, locale resolution, conditional facts, escaped output and repeated rows passed.");
    Ok(())
}
