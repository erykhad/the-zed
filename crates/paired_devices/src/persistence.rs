use anyhow::Result;
use db::{
    query,
    sqlez::{
        bindable::Column, domain::Domain, statement::Statement,
        thread_safe_connection::ThreadSafeConnection,
    },
    sqlez_macros::sql,
};
use gpui::SharedString;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    host::{DeviceId, PairedDevice},
    pairing::TokenHash,
};

/// The Paired Device registry. The database file is shared with upstream
/// Zed, so this domain and its table names are unique to this fork, and new
/// migrations may only add tables, indexes or columns.
pub struct PairedDevicesDb(ThreadSafeConnection);

impl Domain for PairedDevicesDb {
    const NAME: &str = stringify!(PairedDevicesDb);
    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE IF NOT EXISTS paired_devices(
            device_id BLOB PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            token_hash BLOB NOT NULL,
            paired_at INTEGER NOT NULL,
            last_seen_at INTEGER,
            tailscale_device_id TEXT,
            push_token TEXT
        ) STRICT;
    )];
}

db::static_connection!(PairedDevicesDb, []);

/// A registry row. Only the hash of a device's token is ever stored.
#[derive(Clone, Debug)]
pub(crate) struct StoredDevice {
    pub device: PairedDevice,
    pub token_hash: TokenHash,
}

impl Column for StoredDevice {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (device_id, next_index): (Uuid, i32) = Column::column(statement, start_index)?;
        let (name, next_index): (String, i32) = Column::column(statement, next_index)?;
        let (token_hash, next_index): (Vec<u8>, i32) = Column::column(statement, next_index)?;
        let (paired_at, next_index): (i64, i32) = Column::column(statement, next_index)?;
        let (last_seen_at, next_index): (Option<i64>, i32) = Column::column(statement, next_index)?;
        let (tailscale_device_id, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;
        let (push_token, next_index): (Option<String>, i32) =
            Column::column(statement, next_index)?;

        let device = PairedDevice {
            id: DeviceId::from_uuid(device_id),
            name: SharedString::from(name),
            paired_at: OffsetDateTime::from_unix_timestamp(paired_at)?,
            last_seen_at: last_seen_at
                .map(OffsetDateTime::from_unix_timestamp)
                .transpose()?,
            tailscale_device_id,
            push_token,
        };
        let token_hash = TokenHash::from_bytes(&token_hash)?;
        Ok((StoredDevice { device, token_hash }, next_index))
    }
}

impl PairedDevicesDb {
    pub(crate) async fn insert(&self, stored: StoredDevice) -> Result<()> {
        let StoredDevice { device, token_hash } = stored;
        self.insert_device(
            device.id.as_uuid(),
            device.name.to_string(),
            token_hash.as_bytes().to_vec(),
            device.paired_at.unix_timestamp(),
            device.tailscale_device_id,
            device.push_token,
        )
        .await
    }

    query! {
        pub(crate) fn list_devices() -> Result<Vec<StoredDevice>> {
            SELECT device_id, name, token_hash, paired_at, last_seen_at, tailscale_device_id, push_token
            FROM paired_devices
            ORDER BY paired_at
        }
    }

    query! {
        async fn insert_device(device_id: Uuid, name: String, token_hash: Vec<u8>, paired_at: i64, tailscale_device_id: Option<String>, push_token: Option<String>) -> Result<()> {
            INSERT INTO paired_devices (device_id, name, token_hash, paired_at, tailscale_device_id, push_token)
            VALUES ((?), (?), (?), (?), (?), (?))
        }
    }

    query! {
        pub(crate) async fn delete_device(device_id: Uuid) -> Result<()> {
            DELETE FROM paired_devices WHERE device_id = (?)
        }
    }

    query! {
        pub(crate) async fn set_last_seen(last_seen_at: i64, device_id: Uuid) -> Result<()> {
            UPDATE paired_devices SET last_seen_at = (?) WHERE device_id = (?)
        }
    }
}
