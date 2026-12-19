//! What the notification settings reads return and what their writes leave in the table.

use entity::user_notification_settings::Entity;
use sea_orm::{DatabaseConnection, EntityTrait};

use super::{find_by_user_id, find_by_user_ids, upsert, Changes, Model};
use crate::error::Error;
use crate::test_utils::sqlite::{database, seed_user, within_time_limit};
use crate::{users, Id};

/// A change that turns the suggested actions email off.
fn email_off() -> Changes {
    Changes {
        suggested_actions_email_enabled: Some(false),
        ..Default::default()
    }
}

/// The user's stored row, or `None` when there is none.
async fn stored(db: &DatabaseConnection, user_id: Id) -> Option<Model> {
    Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the settings row reads")
}

#[tokio::test]
async fn a_user_who_never_chose_gets_the_email() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;

        let settings = find_by_user_id(&db, user_id).await?;

        assert!(settings.suggested_actions_email_enabled);
        assert!(settings.action_due_reminder_email_enabled);
        assert_eq!(stored(&db, user_id).await, None);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_upsert_with_nothing_supplied_leaves_a_stored_choice_untouched() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;

        upsert(&db, user_id, email_off()).await?;
        assert!(
            !find_by_user_id(&db, user_id)
                .await?
                .suggested_actions_email_enabled
        );
        let before = stored(&db, user_id).await.expect("the choice is stored");

        let settings = upsert(&db, user_id, Changes::default()).await?;

        assert!(!settings.suggested_actions_email_enabled);
        assert_eq!(stored(&db, user_id).await, Some(before));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_batch_read_gives_each_user_their_own_settings() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let (chose, never_chose) = (seed_user(&db).await, seed_user(&db).await);
        upsert(&db, chose, email_off()).await?;

        let settings: Vec<(Id, bool)> = find_by_user_ids(&db, &[chose, never_chose])
            .await?
            .into_iter()
            .map(|row| (row.user_id, row.suggested_actions_email_enabled))
            .collect();

        assert_eq!(settings, vec![(chose, false), (never_chose, true)]);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn deleting_a_user_deletes_their_settings() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        upsert(&db, user_id, email_off()).await?;

        users::Entity::delete_by_id(user_id)
            .exec(&db)
            .await
            .expect("the user deletes");

        assert_eq!(stored(&db, user_id).await, None);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_stored_choice_can_be_turned_back_on() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        upsert(&db, user_id, email_off()).await?;
        let before = stored(&db, user_id).await.expect("the choice is stored");

        let settings = upsert(
            &db,
            user_id,
            Changes {
                suggested_actions_email_enabled: Some(true),
                ..Default::default()
            },
        )
        .await?;

        let after = stored(&db, user_id).await.expect("the choice is stored");
        assert!(settings.suggested_actions_email_enabled);
        assert!(after.suggested_actions_email_enabled);
        assert_eq!(after.created_at, before.created_at);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn changing_one_setting_leaves_the_other_as_chosen() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        upsert(&db, user_id, email_off()).await?;

        let settings = upsert(
            &db,
            user_id,
            Changes {
                action_due_reminder_email_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;

        assert!(!settings.suggested_actions_email_enabled);
        assert!(!settings.action_due_reminder_email_enabled);
        Ok::<(), Error>(())
    })
    .await
}
