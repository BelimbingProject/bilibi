//! Mail clients get the same installation brand as web pages, but carry
//! the logo as a MIME part instead of fetching a short-lived signed URL.
use crate::{Branding, LOGO_MAX_BYTES};
use bilibi_mail::{Attachment, BrandFuture, BrandSource, PreparedBrand};
use tokio::io::AsyncReadExt;
use tokio_postgres::GenericClient;

impl BrandSource for Branding {
    fn current<'a>(&'a self, client: &'a tokio_postgres::Client) -> BrandFuture<'a> {
        Box::pin(async {
            match self.mail_brand(client).await {
                Ok(brand) => brand,
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "warning: mail brand lookup failed: {error:?}"
                    );
                    PreparedBrand::default()
                }
            }
        })
    }
}

impl Branding {
    async fn mail_brand(
        &self,
        client: &tokio_postgres::Client,
    ) -> bilibi_database::Result<PreparedBrand> {
        let stored = self.stored(client).await?;
        let (logo_key, logo) = match self.mail_logo(client, stored.logo).await? {
            Some((key, source)) => (
                Some(key),
                Some(Box::pin(async move {
                    let logo = source.open().await.ok()?;
                    if logo.len > LOGO_MAX_BYTES
                        || !matches!(
                            logo.mime_type.as_deref(),
                            Some("image/png" | "image/jpeg" | "image/webp")
                        )
                    {
                        return None;
                    }
                    let content_type = logo.mime_type.clone().unwrap_or_default();
                    let filename = logo.filename.clone();
                    let mut bytes = Vec::new();
                    if logo.into_reader().read_to_end(&mut bytes).await.is_err() || bytes.is_empty()
                    {
                        return None;
                    }
                    Some(Attachment {
                        filename,
                        content_type,
                        bytes,
                    })
                }) as bilibi_mail::LogoFuture),
            ),
            None => (None, None),
        };

        Ok(PreparedBrand {
            name: stored.name,
            accent: stored.accent,
            logo_key,
            logo,
        })
    }

    async fn mail_logo(
        &self,
        client: &(impl GenericClient + Sync),
        asset: Option<i64>,
    ) -> bilibi_database::Result<Option<(String, bilibi_media::PublicAssetSource)>> {
        let Some(asset) = asset else {
            return Ok(None);
        };
        let Some(operator) = bilibi_tenancy::platform_operator(client).await? else {
            return Ok(None);
        };
        match self
            .media
            .prepare_tenant_public_asset(client, operator.id, asset)
            .await
        {
            Ok(file) => Ok(Some((format!("{}:{asset}", operator.id), file))),
            Err(bilibi_media::Error::Database(error)) => Err(error),
            _ => Ok(None),
        }
    }
}
