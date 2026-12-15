use diesel::sql_types::{BigInt, Bool, Nullable};
use horme::{OptionalExtension as _, RunQueryDsl};

use crate::DataResult;

#[derive(diesel::QueryableByName)]
pub struct Policy {
    #[diesel(sql_type = Nullable<Bool>)]
    pub private_only: Option<bool>,
    #[diesel(sql_type = BigInt)]
    pub revision: i64,
}

impl Policy {
    pub fn effective(&self, configured: bool) -> bool {
        self.private_only.unwrap_or(configured)
    }
}

pub async fn read() -> DataResult<Policy> {
    Ok(
        diesel::sql_query(
            "SELECT private_only, revision FROM room_creation_policy WHERE singleton",
        )
        .get_result(&mut crate::db())
        .await?,
    )
}

/// A stale revision never overwrites another administrator's change.
pub async fn update(private_only: Option<bool>, revision: i64) -> DataResult<Option<Policy>> {
    Ok(diesel::sql_query(
        "UPDATE room_creation_policy SET private_only = $1, revision = revision + 1 \
         WHERE singleton AND revision = $2 RETURNING private_only, revision",
    )
    .bind::<Nullable<Bool>, _>(private_only)
    .bind::<BigInt, _>(revision)
    .get_result(&mut crate::db())
    .await
    .optional()?)
}

#[test]
fn explicit_policy_overrides_both_legacy_defaults() {
    for configured in [true, false] {
        for private_only in [None, Some(true), Some(false)] {
            let policy = Policy {
                private_only,
                revision: 0,
            };
            assert_eq!(
                policy.effective(configured),
                private_only.unwrap_or(configured)
            );
        }
    }
}
