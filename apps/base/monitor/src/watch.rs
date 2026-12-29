//! A server that is down cannot report itself. `bilibi-web watch`, a separate
//! short run every five minutes, asks its health address and hands the answer
//! to [`Monitor::watched`], which mails the owner once when it stops answering
//! and once when it is back.
use crate::{log, Monitor};
use bilibi_database::{Db, Error, Result};
use bilibi_mail::{Address, Mailer, Message};
use std::{fs, path::Path};

/// The owner's address as last read, for the day the database cannot be asked.
const OWNER: &str = "watch-owner";

/// What the health address answered.
#[derive(Clone, Copy)]
pub enum Answer {
    Up,
    NoDatabase,
    Silent,
}

/// Where a watch keeps what it knows between runs.
#[derive(Clone, Copy)]
pub struct Memory<'a> {
    /// Survives a restart of the computer: the owner's address.
    pub data: &'a Path,
    /// Held in memory, so a full disk cannot make it forget what it has sent.
    pub runtime: &'a Path,
}

impl Monitor {
    /// Acts on one answer. It reads the database only when the answer is
    /// [`Answer::Up`]. `instance` names the service in the mail.
    pub async fn watched(
        &self,
        db: &mut Db,
        memory: Memory<'_>,
        instance: &str,
        answer: Answer,
    ) -> Result<()> {
        let owner = memory.data.join(OWNER);
        let (failing, told) = (memory.runtime.join("failing"), memory.runtime.join("told"));
        let origin = &self.origin;
        let what = match answer {
            Answer::Up => {
                let _ = fs::remove_file(&failing);
                match self.contact(db).await {
                    Ok(Some(address)) => fs::write(&owner, address).map_err(|_| Error::Internal)?,
                    // Emails are off or cannot be sent: forget the address.
                    Ok(None) => {
                        let _ = fs::remove_file(&owner);
                        let _ = fs::remove_file(&told);
                    }
                    Err(error) => log("the owner's address was not read", &error.to_string()),
                }
                let back = format!("{origin} is answering again.\n");
                if told.exists() && mail(db, &owner, "The server is back", back).await {
                    fs::remove_file(&told).map_err(|_| Error::Internal)?;
                }
                return Ok(());
            }
            Answer::NoDatabase => "cannot reach its database",
            Answer::Silent => "has stopped answering",
        };
        if told.exists() {
            return Ok(());
        }
        // One bad answer may be a release switch or a restart.
        if !failing.exists() {
            return fs::write(&failing, "").map_err(|_| Error::Internal);
        }
        let text = format!(
            "{origin} {what}.\n\nTo see why, run this on the server:\nsudo journalctl -u bilibi@{instance} -n 50\n"
        );
        if mail(db, &owner, "The server is down", text).await {
            fs::write(&told, "").map_err(|_| Error::Internal)?;
        }
        Ok(())
    }

    /// Where to write to the owner, while server emails are on and can be sent.
    async fn contact(&self, db: &mut Db) -> Result<Option<String>> {
        if !self.email_on(db).await? || self.mailer.ready(db).await.is_err() {
            return Ok(None);
        }
        let Some(tenant) = Self::operator(db).await? else {
            return Ok(None);
        };
        self.owner_address(db, tenant).await
    }
}

/// Sends with the `MAIL_*` settings alone: the registered mailer reads the
/// database, which may be what is down.
async fn mail(db: &mut Db, owner: &Path, subject: &str, text: String) -> bool {
    let Ok(address) = fs::read_to_string(owner) else {
        return false;
    };
    let sent = async {
        let to = Address::new(None, address.trim())?;
        let message = Message::text(to, subject, text);
        Mailer::from_env()?.deliver(db, &message).await
    }
    .await;
    match sent {
        Ok(_) => true,
        Err(error) => {
            log("the server email was not sent", &error.to_string());
            false
        }
    }
}
