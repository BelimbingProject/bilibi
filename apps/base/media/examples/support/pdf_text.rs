//! Run the real sandbox against documents from the business PDF renderer.
use super::{actor, eicar, internal, setting, setup, FixtureScanner};
use bilibi_base::artifacts::pdf::{render, Block, Document};
use bilibi_database::{Db, Result};
use bilibi_media::{Error, Media, SERVICE};
use serde_json::json;
use std::sync::Arc;

pub(super) async fn run(pool: &bilibi_database_pool::Pool, db: &mut Db) -> Result<()> {
    let setup = setup(pool, db, None).await?;
    let mut check = bilibi_walkthrough_fixture::checking().await?;
    let media = setup.services.get::<Media>(SERVICE)?;
    let manager = actor(&setup, &check, 1, 1).await?;
    let assets = async |check: &tokio_postgres::Client| -> Result<i64> {
        Ok(check
            .query_one(
                "SELECT count(*) FROM base_media_assets WHERE tenant_id=1",
                &[],
            )
            .await?
            .get(0))
    };
    let before = assets(&check).await?;
    let document = |title: &str, blocks| {
        render(&Document {
            title: title.into(),
            metadata: Default::default(),
            blocks,
        })
        .map_err(internal)
    };
    let invoice = document("Invoice 00034", vec![Block::Text("Total 108.00".into())])?;
    let text = read_upload(&media, db, &manager, &invoice).await?;
    assert!(!db.holds());
    assert!(text.contains("Invoice 00034") && text.contains("Total 108.00"));
    println!("ok: selectable text and leading zeroes, connection released");

    let invoice_pages = |count| {
        let blocks = (2..=count)
            .flat_map(|page| {
                [
                    Block::PageBreak,
                    Block::Text(format!("Amount on page {page}")),
                ]
            })
            .collect();
        document("First", blocks)
    };
    let five = invoice_pages(5)?;
    let pages = media
        .pdf_text(db, &manager, &five)
        .await
        .map_err(internal)?;
    assert!(pages.contains("First") && pages.contains("Amount on page 5"));
    let six = invoice_pages(6)?;
    let refusal = media.pdf_text(db, &manager, &six).await.unwrap_err();
    assert!(matches!(refusal, Error::TooManyPdfPages));
    assert_eq!(refusal.to_string(), "Choose a PDF with 5 pages or fewer.");
    println!("ok: fifth page included, six pages refused without partial text");

    for bytes in [
        document("", vec![])?,
        b"%PDF-1.7\nbroken\n%%EOF".to_vec(),
        b"not a PDF".to_vec(),
    ] {
        assert!(matches!(
            media.pdf_text(db, &manager, &bytes).await,
            Err(Error::InvalidUpload)
        ));
    }
    assert!(matches!(
        media.pdf_text(db, &manager, &vec![0; (8 << 20) + 1]).await,
        Err(Error::InvalidSize)
    ));
    println!("ok: blank page, damage, wrong type and oversize refused");

    setting(&setup, &mut check, "media.scan.policy", json!("required")).await?;
    assert!(matches!(
        media.pdf_text(db, &manager, &invoice).await,
        Err(Error::ScanningRequired)
    ));
    let scanner = Arc::new(FixtureScanner::new(&setup.root));
    media.bind_scanner(scanner)?;
    let mut marked = b"%PDF-1.7\n%".to_vec();
    marked.extend(eicar());
    marked.extend_from_slice(b"\n%%EOF");
    assert!(matches!(
        media.pdf_text(db, &manager, &marked).await,
        Err(Error::Quarantined)
    ));
    assert!(media.pdf_text(db, &manager, &invoice).await.is_ok());
    assert_eq!(before, assets(&check).await?);
    println!("ok: required scanner, infected and clean inputs, no stored asset");
    Ok(())
}

/// A worker can outlive its entry briefly. Even a replacement cannot take
/// the same memory until the last reader releases it.
async fn read_upload(
    media: &Media,
    db: &mut Db,
    scope: &bilibi_tenancy::Scope,
    invoice: &[u8],
) -> Result<String> {
    use bilibi_ui::{ClientEntry, UploadBudget, UploadError, UploadSpec, Uploads};
    let size = invoice.len() as u64;
    let budget = UploadBudget::default();
    let mut uploads = Uploads::new([UploadSpec::new("file", size)]);
    let mut next = 0;
    let mut choose = |uploads: &mut Uploads| {
        let file = ClientEntry {
            client_ref: "1".into(),
            name: "document.pdf".into(),
            content_type: "application/pdf".into(),
            size,
        };
        uploads
            .register("file", vec![file], &mut next)
            .expect("file input");
        next
    };
    let id = choose(&mut uploads);
    assert!(uploads.entries("file").next().unwrap().share().is_none());
    uploads
        .append(id, 0, invoice, &budget, size)
        .expect("file fits");
    let shared = uploads
        .entries("file")
        .next()
        .unwrap()
        .share()
        .expect("complete");
    assert!(std::ptr::eq(shared.bytes(), uploads.ready("file")[0].bytes));
    let replacement = choose(&mut uploads);
    assert!(!uploads.contains(id));
    assert!(matches!(
        uploads.append(replacement, 0, invoice, &budget, size),
        Err(Some(UploadError::Busy))
    ));
    let text = media
        .pdf_text(db, scope, shared.bytes())
        .await
        .map_err(internal)?;
    drop(shared);
    let retry = choose(&mut uploads);
    uploads
        .append(retry, 0, invoice, &budget, size)
        .expect("released");
    let reader = uploads
        .entries("file")
        .next()
        .unwrap()
        .share()
        .expect("complete");
    assert_eq!(uploads.consume("file")[0].bytes, reader.bytes());
    println!("ok: only complete uploads shared, replacement still budgeted, save need not wait");
    Ok(text)
}
