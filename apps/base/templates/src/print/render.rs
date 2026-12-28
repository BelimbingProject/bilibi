use super::{
    facts::{CheckedFacts, PrintValue},
    layout::{Block, Column},
    Checked, Problem,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bilibi_artifacts::{InlineDocument, PdfPaper};
use bilibi_ui::{Accent, Assets};
use qrcode::{render::svg, QrCode};
use std::{
    fmt::{self, Write},
    sync::OnceLock,
};

const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn fragment(
    blocks: &[Block],
    facts: &CheckedFacts<'_>,
    language: &str,
) -> Checked<String> {
    let mut html = Html::new(language);
    html.blocks(blocks, facts)
        .map_err(|_| Problem::new("layout", "The rendered print layout exceeds 4 MiB."))?;
    Ok(html.text)
}

pub(super) fn document(
    fragment: String,
    language: &str,
    title: &str,
    paper: PdfPaper,
    accent: Accent,
) -> Checked<InlineDocument> {
    let mut html = Html::new(language);
    html.document(&fragment, title, paper, accent)
        .map_err(|_| Problem::new("layout", "The rendered print layout exceeds 4 MiB."))?;
    Ok(InlineDocument::new(html.text, paper))
}

struct Html<'a> {
    text: String,
    language: &'a str,
}

impl Write for Html<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.text.len() + text.len() > MAX_HTML_BYTES {
            return Err(fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

impl<'a> Html<'a> {
    fn new(language: &'a str) -> Self {
        Self {
            text: String::new(),
            language,
        }
    }

    fn document(
        &mut self,
        fragment: &str,
        title: &str,
        paper: PdfPaper,
        accent: Accent,
    ) -> fmt::Result {
        static FONT: OnceLock<String> = OnceLock::new();
        let font = FONT.get_or_init(|| {
            let asset = Assets::get("/fonts/instrument-sans-variable.woff2")
                .expect("registered print font");
            format!(
                "data:{};base64,{}",
                asset.content_type,
                STANDARD.encode(asset.bytes.as_ref())
            )
        });
        self.write_str("<!doctype html><html lang=\"")?;
        self.escaped(self.language)?;
        write!(
            self,
            "\" data-accent=\"{}\"{}><head><meta charset=\"utf-8\">",
            accent.as_str(),
            if matches!(paper, PdfPaper::Custom { .. }) {
                " data-paper=\"custom\""
            } else {
                ""
            }
        )?;
        self.write_str(concat!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; ",
            "style-src 'unsafe-inline'; font-src data:; img-src data:; ",
            "base-uri 'none'; form-action 'none'\">"
        ))?;
        self.element("title", title)?;
        write!(
            self,
            "<style>@font-face{{font-family:'Instrument Sans';src:url('{font}') format('woff2');font-weight:400 700}}{}</style></head><body><main>",
            include_str!("document.css"),
        )?;
        self.write_str(fragment)?;
        self.write_str("</main></body></html>")
    }

    fn escaped(&mut self, text: &str) -> fmt::Result {
        let mut start = 0;
        for (index, ch) in text.char_indices() {
            let escape = match ch {
                '&' => "&amp;",
                '<' => "&lt;",
                '>' => "&gt;",
                '"' => "&quot;",
                '\'' => "&#39;",
                '\0' => "�",
                _ => continue,
            };
            self.write_str(&text[start..index])?;
            self.write_str(escape)?;
            start = index + ch.len_utf8();
        }
        self.write_str(&text[start..])
    }

    fn element(&mut self, tag: &str, text: &str) -> fmt::Result {
        write!(self, "<{tag}>")?;
        self.escaped(text)?;
        write!(self, "</{tag}>")
    }

    fn multiline(&mut self, text: &str) -> fmt::Result {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        for (index, line) in text.split('\n').enumerate() {
            if index != 0 {
                self.write_str("<br>")?;
            }
            self.escaped(line)?;
        }
        Ok(())
    }

    fn value(&mut self, value: PrintValue<'_>) -> fmt::Result {
        match value {
            PrintValue::Text(text) => self.multiline(text),
            PrintValue::Integer(number) => write!(self, "{number}"),
            PrintValue::Decimal(number) => write!(self, "{number}"),
            PrintValue::Money {
                amount,
                currency,
                places,
            } => {
                let shown = bilibi_locale::money_in_full(amount, places);
                write!(self, "{currency} {shown}")
            }
            PrintValue::Date(date) => self.escaped(&bilibi_datetime::date_in(self.language, date)),
            PrintValue::Boolean(flag) => write!(self, "{flag}"),
            PrintValue::Address(lines) => {
                for (index, line) in lines.iter().enumerate() {
                    if index != 0 {
                        self.write_str("<br>")?;
                    }
                    self.multiline(line)?;
                }
                Ok(())
            }
            PrintValue::Raster { mime, bytes } => self.image("print-raster", mime, bytes),
            PrintValue::QrCode(url) => {
                let code = QrCode::new(url).map_err(|_| fmt::Error)?;
                let svg = code
                    .render::<svg::Color<'_>>()
                    .min_dimensions(182, 182)
                    .build();
                self.image("print-qr", "image/svg+xml", svg.as_bytes())
            }
            PrintValue::Rows(_) => unreachable!("the compiler requires scalar facts here"),
        }
    }

    fn image(&mut self, class: &str, mime: &str, bytes: &[u8]) -> fmt::Result {
        write!(
            self,
            "<img class=\"{class}\" alt=\"\" src=\"data:{mime};base64,{}\">",
            STANDARD.encode(bytes),
        )
    }

    fn blocks(&mut self, blocks: &[Block], facts: &CheckedFacts<'_>) -> fmt::Result {
        for block in blocks {
            match block {
                Block::Heading { text } => self.element("h1", text)?,
                Block::Paragraph { text } => self.element("p", text)?,
                Block::Field { field, label } => {
                    if let Some(value) = facts.get(field.as_str()) {
                        self.write_str("<dl>")?;
                        self.element("dt", label.as_deref().expect("compiled field label"))?;
                        self.write_str("<dd>")?;
                        self.value(*value)?;
                        self.write_str("</dd></dl>")?;
                    }
                }
                Block::Section { heading, blocks } => {
                    self.write_str("<section>")?;
                    self.element("h2", heading)?;
                    self.blocks(blocks, facts)?;
                    self.write_str("</section>")?;
                }
                Block::IfPresent { field, blocks } => {
                    if facts.contains_key(field.as_str()) {
                        self.blocks(blocks, facts)?;
                    }
                }
                Block::Table { rows, columns } => {
                    if let Some(PrintValue::Rows(rows)) = facts.get(rows.as_str()) {
                        self.table(rows, columns)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn table(&mut self, rows: &[super::facts::PrintFacts<'_>], columns: &[Column]) -> fmt::Result {
        self.write_str("<table><thead><tr>")?;
        for column in columns {
            self.write_str(if column.numeric {
                r#"<th scope="col" class="numeric">"#
            } else {
                r#"<th scope="col">"#
            })?;
            self.escaped(column.heading.as_deref().expect("compiled column heading"))?;
            self.write_str("</th>")?;
        }
        self.write_str("</tr></thead><tbody>")?;
        for row in rows {
            self.write_str("<tr>")?;
            for column in columns {
                self.write_str(if column.numeric {
                    r#"<td class="numeric">"#
                } else {
                    "<td>"
                })?;
                if let Some((_, value)) = row.iter().find(|(id, _)| *id == column.field) {
                    self.value(*value)?;
                }
                self.write_str("</td>")?;
            }
            self.write_str("</tr>")?;
        }
        self.write_str("</tbody></table>")
    }
}
