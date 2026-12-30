//! Shared WYSIWYG document print preview (`templates/document_preview.html`).
//! Used for quotations, sales orders, delivery orders, invoices, bills, and
//! purchase orders. The browser print button (`[data-print-button]`) triggers
//! `window.print()` via `assets/ui.js`, and `@media print` in `history_and_print.css` prints
//! only `[data-print-sheet]`.
use askama::Template;

#[derive(Clone, Debug)]
pub struct PreviewLine {
    pub description: String,
    pub qty: String,
    pub unit: String,
    pub unit_price: String,
    pub tax: String,
    pub total: String,
}

#[derive(Template, Clone, Debug, Default)]
#[template(path = "document_preview.html")]
pub struct DocumentPreview {
    pub company_name: String,
    pub doc_title: String,
    pub customer_name: String,
    pub customer_code: String,
    pub reference: String,
    pub price_on: String,
    pub valid_until: String,
    pub currency: String,
    pub lines: Vec<PreviewLine>,
    pub subtotal: String,
    pub tax_total: String,
    pub grand_total: String,
    pub close_event: String,
}
