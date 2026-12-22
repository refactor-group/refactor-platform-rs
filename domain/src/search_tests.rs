use super::*;
use crate::user_roles;
use chrono::Utc;

fn user_with_roles(roles: Vec<user_roles::Model>) -> users::Model {
    users::Model {
        id: Id::new_v4(),
        email: "search-visibility@test.dev".to_string(),
        first_name: "Scope".to_string(),
        last_name: "Test".to_string(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        default_coaching_session_duration_minutes: crate::duration::Duration::default_minutes(),
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
        roles,
        invite_status: None,
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
    }
}

fn role(role: Role, organization_id: Option<Id>) -> user_roles::Model {
    user_roles::Model {
        id: Id::new_v4(),
        role,
        organization_id,
        user_id: Id::new_v4(),
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
    }
}

#[test]
fn visibility_for_a_regular_member_has_membership_but_no_admin_orgs() {
    let org = Id::new_v4();
    let user = user_with_roles(vec![role(Role::User, Some(org))]);
    let visibility = visibility_for(&user);
    assert_eq!(visibility.user_id, user.id);
    assert!(!visibility.is_super_admin);
    assert!(visibility.admin_org_ids.is_empty());
    assert_eq!(visibility.member_org_ids, vec![org]);
}

#[test]
fn visibility_for_an_org_admin_is_both_admin_and_member_of_that_org() {
    let admin_org = Id::new_v4();
    let member_org = Id::new_v4();
    let user = user_with_roles(vec![
        role(Role::Admin, Some(admin_org)),
        role(Role::User, Some(member_org)),
    ]);
    let visibility = visibility_for(&user);
    assert!(!visibility.is_super_admin);
    assert_eq!(visibility.admin_org_ids, vec![admin_org]);
    assert_eq!(visibility.member_org_ids, vec![admin_org, member_org]);
}

#[cfg(feature = "mock")]
mod mock_tests {
    use super::*;
    use crate::coaching_relationships;
    use sea_orm::{DatabaseBackend, MockDatabase};

    // The resolver-level tests live with the resolvers in
    // entity_api/src/search/visibility_mock_tests.rs.

    #[tokio::test]
    async fn a_member_with_no_visible_relationships_never_reaches_the_searchers() {
        // One canned result: the visibility resolution finds nothing. Were any
        // searcher to run anyway, its query would find no canned result and fail.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<coaching_relationships::Model>::new()])
            .into_connection();
        let visibility = Visibility {
            user_id: Id::new_v4(),
            is_super_admin: false,
            admin_org_ids: vec![],
            member_org_ids: vec![Id::new_v4()],
        };
        let spec = Spec {
            q_raw: "quarterly".to_string(),
            query: "quarterly".to_string(),
            types: vec![
                HitType::CoachingSession,
                HitType::Goal,
                HitType::Action,
                HitType::Agreement,
                HitType::Topic,
            ],
            coaching_relationship_id: None,
            filters: Filters::default(),
            limit: 10,
            cursor: None,
        };

        search(&db, &visibility, spec).await.expect("searches");

        assert_eq!(
            db.into_transaction_log().len(),
            1,
            "only the visibility resolution may hit the database"
        );
    }
}

#[test]
fn visibility_for_super_admin_requires_the_global_role_row() {
    let org = Id::new_v4();
    // An org-scoped SuperAdmin row is not the global role.
    let scoped = user_with_roles(vec![role(Role::SuperAdmin, Some(org))]);
    assert!(!visibility_for(&scoped).is_super_admin);

    let global = user_with_roles(vec![role(Role::SuperAdmin, None)]);
    assert!(visibility_for(&global).is_super_admin);
}

// --- merge_and_paginate: the cross-searcher response sort and page cut --------

mod merge_tests {
    use super::*;
    use crate::status::Status;
    use crate::topic_status::Status as TopicStatus;

    fn core(score: f32, id: Id) -> Core {
        Core {
            id,
            score,
            title: "t".to_string(),
            snippet: None,
            created_at: Utc::now().into(),
            updated_at: None,
        }
    }

    fn goal(score: f32, id: Id) -> Hit {
        Hit::Goal(GoalHit {
            core: core(score, id),
            organization_id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            status: Status::NotStarted,
            created_in_session_id: None,
        })
    }

    fn action(score: f32, id: Id) -> Hit {
        Hit::Action(ActionHit {
            core: core(score, id),
            organization_id: Id::new_v4(),
            coaching_session_id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            goal_id: None,
            status: Status::InProgress,
            due_by: None,
            session_date: Utc::now().naive_utc(),
            session_title: String::new(),
        })
    }

    fn topic(score: f32, id: Id) -> Hit {
        Hit::Topic(TopicHit {
            core: core(score, id),
            organization_id: Id::new_v4(),
            coaching_session_id: Id::new_v4(),
            coaching_relationship_id: Id::new_v4(),
            status: TopicStatus::Open,
        })
    }

    fn transcript(session_id: Id) -> Hit {
        Hit::Transcript(TranscriptHit {
            core: core(0.5, Id::new_v4()),
            organization_id: Id::new_v4(),
            transcription_id: Id::new_v4(),
            coaching_session_id: session_id,
            coaching_relationship_id: Id::new_v4(),
            session_date: Utc::now().naive_utc(),
            start_ms: 0,
            end_ms: 1000,
            speaker_label: "Speaker A".to_string(),
        })
    }

    fn ids(hits: &[Hit]) -> Vec<Id> {
        hits.iter().map(|h| h.core().id).collect()
    }

    #[test]
    fn a_transcript_hit_is_titled_after_its_session() {
        let known = Id::new_v4();
        let mut hits = vec![transcript(known), transcript(Id::new_v4())];
        assert_eq!(title_session_ids(&mut hits)[0], known);

        let titles = HashMap::from([(known, "Career growth".to_string())]);
        apply_session_titles(&mut hits, &titles);

        assert_eq!(hits[0].core().title, "Career growth");
        // An unresolved session leaves what the searcher wrote.
        assert_eq!(hits[1].core().title, "t");
    }

    #[test]
    fn merge_orders_by_score_desc_then_type_then_id() {
        let low = Id::from_u128(1);
        let high = Id::from_u128(2);
        let top = Id::from_u128(3);
        // Equal scores: Action sorts before Goal (type ASC), then id ASC
        // within a type. A higher score beats both regardless of type.
        let (hits, next) = merge_and_paginate(
            vec![
                goal(0.5, high),
                topic(0.9, top),
                goal(0.5, low),
                action(0.5, high),
            ],
            25,
        );
        assert_eq!(ids(&hits), vec![top, high, low, high]);
        assert_eq!(
            hits.iter().map(Hit::hit_type).collect::<Vec<_>>(),
            vec![
                HitType::Topic,
                HitType::Action,
                HitType::Goal,
                HitType::Goal
            ]
        );
        assert!(next.is_none());
    }

    #[test]
    fn a_full_page_without_overflow_has_no_next_cursor() {
        let (hits, next) =
            merge_and_paginate(vec![goal(0.3, Id::new_v4()), goal(0.2, Id::new_v4())], 2);
        assert_eq!(hits.len(), 2);
        assert!(next.is_none());
    }

    #[test]
    fn the_overflow_row_yields_a_cursor_keyed_on_the_last_returned_hit() {
        let last_returned = Id::from_u128(7);
        let (hits, next) = merge_and_paginate(
            vec![
                goal(0.9, Id::new_v4()),
                action(0.5, last_returned),
                topic(0.1, Id::new_v4()),
            ],
            2,
        );
        assert_eq!(hits.len(), 2);
        let cursor = Cursor::decode(&next.expect("cursor")).expect("decodes");
        assert_eq!(
            cursor,
            Cursor {
                score: 0.5,
                hit_type: HitType::Action,
                id: last_returned,
            }
        );
    }

    #[test]
    fn no_hits_is_an_empty_page_without_a_cursor() {
        let (hits, next) = merge_and_paginate(vec![], 25);
        assert!(hits.is_empty());
        assert!(next.is_none());
    }
}
