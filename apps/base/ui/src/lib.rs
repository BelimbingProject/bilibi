//! Shared UI: document/shell templates, the component primitives in
//! `templates/components.html` with their typed models, the feedback, dialog
//! and tab components (`feedback.rs`), the icon registry and
//! the vendored asset allowlist. Only shared fragments may use `safe`.
use askama::Template;
pub mod download;
pub mod page;

// Lets the shared macro file name this crate's items as `bilibi_ui::...` from
// inside the crate and from every importing module alike.
extern crate self as bilibi_ui;

mod assets;
pub use assets::{dev_asset, Assets, DevAsset, PublicAsset, StaticAsset, PUBLIC_ASSETS};

mod auth;
pub mod board;
pub mod calendar;
mod chart;
mod chart_window;
mod coded_field;
pub use coded_field::CodedField;
mod colour;
pub use colour::{ColourChoice, ColourInput, ColourRole};
mod components;
mod drops;
pub use drops::{drag_attributes, AddToItem, AddToMenu, DropZone};
mod worksheet;
pub use worksheet::{
    Worksheet, WorksheetCellKind, WorksheetColumn, WorksheetRow, WorksheetSummaryRow,
};
mod document_preview;
pub use document_preview::{DocumentPreview, PreviewLine};
mod error_page;
mod feedback;
mod feedback_specimen;
pub mod flex_sample;
pub mod flex_table;
pub mod forms;
pub mod history;
mod html;
mod icons;
mod phone_list;
mod phone_table_sample;
pub use icons::{Icons, SvgIcon};
pub mod inline;
mod inline_specimen;
pub mod list_columns;
pub mod list_state;
pub mod lists;
mod markdown;
pub use markdown::Markdown;
mod markup;
pub use markup::opens_with_table as card_opens_with_table;
mod file_preview;
mod live_transport;
mod mail_frame;
pub use file_preview::FilePreview;
pub use live_transport::{body_digest, LIVE_EVENT_LIMIT, LIVE_EVENT_TOO_LARGE, SECRET_SHOWN};
pub use mail_frame::MailFrame;
mod field_labels;
mod page_history;
mod page_search;
pub mod params;
pub use field_labels::FieldLabels;
mod record_fields;
mod record_reference;
pub use record_fields::{
    record_field, PersonalDataClass, RecordField, RecordFieldType, RECORD_FIELDS,
};
pub use record_reference::{NamedKind, PickerHit, RecordPicker, RecordState, RelatedRecord};
mod portal;
mod time_zone;
pub use time_zone::{TimeZoneFact, TimeZoneField};
mod accent;
mod brand;
mod chat;
mod confirm_phrase;
mod section;
mod settings;
mod shell;
mod softphone;
mod specimen;
mod stat_strip;
mod statusbar;
mod step_list;
mod step_up_code;
mod step_up_gate;
mod table_tab;
mod wordmark;
pub use accent::AccentPicker;
pub use brand::{Accent, Brand, PRODUCT};
pub use chat::{MentionChoice, MentionInput, MessageThread, ReplyNotifier, ThreadMessage};
pub use confirm_phrase::{ConfirmPhrase, DELETION_PHRASE_FIELD};
pub use softphone::{CallAction, CallPhase, PhoneHealth, Softphone, SoftphoneAction};
pub mod upload;
pub mod workspace;
pub use portal::{
    PortalCard, PortalCardLink, PortalDocument, PortalForm, PortalLayout, PortalLink,
};
pub use shell::{
    company_bar, navigation, navigation_unpinned, tenant_bar, AppShell, BuildTime, CompanyChoice,
    DisplayPreferences, FeedbackButton, Framed, NavNode, ShellContext, StandaloneReview,
    TenantChoice, TenantSwitchButton, VersionBadge, VersionComponent,
};

pub use auth::{
    AuthLayout, ForgotForm, ForgotPasswordPage, InvitationForm, InvitationPage,
    InvitationResultPage, LoginForm, LoginPage, LoginWorkspace, ResetForm, ResetPasswordPage,
    SignInChallengePage, VerifyEmailPage, COMPANY_ARCHIVED, CREDENTIALS_REJECTED, PASSWORD_RESET,
    RESET_LINK_INVALID, RESET_REQUESTED, SESSION_EXPIRED, SIGN_IN_THROTTLED, WORKSPACE_UNAVAILABLE,
};
pub use chart::{Chart, ChartKind, Series, MAX_CATEGORIES, MAX_SERIES, MAX_SLICES};
pub use components::{
    active_badge, button_class, card_body_class, card_flat, card_outer_class, file_size,
    form_class, page_class, progress_max, progress_percent, section_heading_class, status_badge,
};
pub use components::{
    ActionLink, AppFrame, BackLink, Badge, BadgeKind, Button, ButtonVariant, Card, Chrome, Cluster,
    CopyButton, CreateButton, DayKind, DayMonth, DayTile, ExpandableCard, Fact, Facts, Fold,
    Header, Icon, IconButton, IconContext, IconKind, IdentityImage, IdentityImageKind,
    IdentityImageSize, LivePanelAnchor, LivePanelStack, Page, PageVariant, ProgressBar,
    SectionHeading, Toggle, DEMOTED_ACTION_CLASS, NO_COUNT, WEEKDAYS,
};
pub use error_page::{
    copy_for, debug_document, desk_required_copy, download_refused_copy, download_refused_copy_to,
    error_card, error_document, portal_copy_for, portal_error_document, staff_portal_copy,
    DebugFrame, DebugReport, ErrorCopy,
};
pub use feedback::{
    forbidden, forbidden_server_owner, forbidden_without_permission, stale_record, status_badges,
    Alert, ConfirmDialog, ConnectionBanners, CreateDialog, DestructiveConfirm, ErrorSummary, Flash,
    FlashGroup, FlashMap, FloatingFlashGroup, Modal, ModalWidth, NoticeKind, PanelNotice,
    StatusKind, SummaryItem, Tab, Tabs, AUTO_DISMISS_MS, NO_FLASH,
};
pub use feedback_specimen::FeedbackSpecimen;
pub use flex_table::{
    Cell, ColumnKind, ColumnType, Cost, FlexColumn, FlexRow, FlexTable, Instant, InstantView, Lens,
    Plain, RowMode, SaveViewDraft, Scale, Selection, Typed, ViewLink, ViewsBar,
};
pub use forms::{
    choices, described_by, error_sentence, field_base_class, field_class, field_inset_class,
    field_state_class, summary_sentence, translate_error, AddMore, Attrs, Choice, CodeInput,
    Combobox, Field, Form, InputKind, LabelPlacement, LocationAction, LocationReport, MultiSelect,
    OptionList, ProofInput, ProofMethod, RadioGroup, Restricted, RestrictedField, Reveal,
    SecretInput, StepUp, StoredReveal, RESTRICTED_REASON, SECRET_MASK,
};
pub use html::Html;
pub use inline::{
    CommitOutcome, CommitStates, CommitStatus, InlineChoice, InlineEdit, InlineField, InlineForm,
    InlineLongText, InlinePicker, InlineSection,
};
pub use inline_specimen::{inline_specimen_values, InlineSpecimen};
pub use list_columns::{BuiltinColumn, ColumnsOutcome, ListColumns};
pub use list_state::{
    matches_search, Filter, ListSpec, ListState, PageCounts, PageWindow, SortDir,
};
pub use lists::{
    Column, EmptyState, FilterToolbar, Pagination, RecordLink, Row, SortView, StackedTable, Table,
    TableEmpty, ToolbarControl,
};
pub use page_history::{page_history_anchor, with_page_history, PAGE_HISTORY};
pub use page_search::{page_search, RecordGroup, RecordHit, SearchPage, SearchRecords};
pub use settings::{SettingsTab, SETTINGS_LOCATION};
pub use specimen::ComponentsSpecimen;
pub use stat_strip::{
    stat_strip_columns, stat_strip_has_item_links, stat_strip_rule_class, RecordFacts, StatItem,
    StatKind, StatStrip, StatTone,
};
pub use statusbar::{StatusbarPanel, StatusbarTag};
pub use step_list::{StepCard, StepList};
pub use step_up_code::{
    proof_methods, StepUpCode, StepUpKind, StepUpPost, StepUpSlot, STEP_UP_CODE_FIELD,
    STEP_UP_METHOD_FIELD,
};
pub use step_up_gate::StepUpGate;
pub use table_tab::{ColumnOrder, TabColumn};
pub use upload::{
    BesideUpload, ChunkOutcome, ClientEntry, FileInput, ReadyFile, Registration, UploadBudget,
    UploadBuffer, UploadEntry, UploadError, UploadPreview, UploadSpec, UploadedFile, Uploads,
};
pub use wordmark::WordmarkSize;

/// The HTML document around a page. `title` is the page's own name, or the brand's name when a page has none.
#[derive(Template)]
#[template(path = "document.html")]
pub struct Document<'a> {
    /// Whose name ends the tab title, whose logo is the tab icon and whose
    /// accent the page is drawn in.
    pub brand: &'a Brand,
    pub title: &'a str,
    pub body: &'a str,
    /// The account's explicit `light`/`dark` choice, stamped on `<html>` so the
    /// first paint is themed; anything else follows the device.
    pub theme: &'a str,
}

pub struct Renderer;
impl Renderer {
    pub fn render<T: Template>(&self, template: T) -> std::result::Result<String, askama::Error> {
        template.render()
    }
}
inventory::submit! {
    bilibi_module_registry::Module {
        id:"base/ui",layer:bilibi_module_registry::Layer::Base,dependencies:&["base/module_registry","base/database"],migrations:&[],
        services:&[bilibi_module_registry::Service {id:"base/ui.renderer",factory:|_|Ok(std::sync::Arc::new(Renderer))}],
    }
}
