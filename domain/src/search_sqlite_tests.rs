//! Pins search's relationship visibility to direct access. `visible_to` (the SQL
//! form search scopes on) and `is_participant_and_member` (the in-memory check every
//! direct read goes through) are two expressions of one rule; this runs the real
//! query over an access matrix and requires them to agree on every pair.

use std::collections::BTreeSet;

use chrono::Utc;
use entity::status::Status;
use entity::topic_status::Status as TopicStatus;
use entity::{coaching_relationships, organizations, user_roles, users, Id};
use entity_api::search::resolve_visible_relationship_ids;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};

use super::{search, visibility_for, Cursor, Filters, GoalFilter, Hit, HitType, Results, Spec};
use crate::coaching_relationships::Visibility;
use crate::test_utils::sqlite::{
    self, seed_organization, seed_user, seed_user_as, within_time_limit,
};
use crate::users::Role;

async fn seed_relationship(
    db: &DatabaseConnection,
    coach_id: Id,
    coachee_id: Id,
    organization_id: Id,
) -> coaching_relationships::Model {
    let id = Id::new_v4();
    let now = Utc::now();
    coaching_relationships::ActiveModel {
        id: Set(id),
        organization_id: Set(organization_id),
        coach_id: Set(coach_id),
        coachee_id: Set(coachee_id),
        kind: Set(crate::coaching_relationship_kind::Kind::Coaching),
        slug: Set(format!("relationship-{id}")),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the relationship is seeded")
}

async fn seed_role(db: &DatabaseConnection, user_id: Id, role: Role, organization_id: Option<Id>) {
    let now = Utc::now();
    user_roles::ActiveModel {
        id: Set(Id::new_v4()),
        role: Set(role),
        organization_id: Set(organization_id),
        user_id: Set(user_id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the role is seeded");
}

/// The user with `roles` populated, as `AuthenticatedUser` hands it over.
async fn load_user(db: &DatabaseConnection, id: Id) -> users::Model {
    let mut user = users::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the user loads")
        .expect("the user exists");
    user.roles = user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(id))
        .all(db)
        .await
        .expect("the roles load");
    user
}

#[tokio::test]
async fn search_visibility_matches_direct_access_for_every_user_and_relationship() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);

        let coach = seed_user(&db).await;
        let removed_coachee = seed_user(&db).await;
        let org_admin = seed_user(&db).await;
        let bystander = seed_user(&db).await;
        let wrong_org_coachee = seed_user(&db).await;
        let two_org_coach = seed_user(&db).await;

        // Coach is a member of A only; the coachee was removed from A and holds no role.
        seed_role(&db, coach, Role::User, Some(org_a)).await;
        // Admin of A who coaches one A relationship: sees it, but the Admin role
        // adds nothing for the other A relationships.
        seed_role(&db, org_admin, Role::Admin, Some(org_a)).await;
        // Member of A whose only relationship is in B.
        seed_role(&db, bystander, Role::User, Some(org_a)).await;
        // Coachee in an A and a B relationship, but a member of B only.
        seed_role(&db, wrong_org_coachee, Role::User, Some(org_b)).await;
        // Coaches in both organizations and is a member of both.
        seed_role(&db, two_org_coach, Role::User, Some(org_a)).await;
        seed_role(&db, two_org_coach, Role::Admin, Some(org_b)).await;

        let relationships = vec![
            seed_relationship(&db, coach, removed_coachee, org_a).await,
            seed_relationship(&db, org_admin, wrong_org_coachee, org_a).await,
            seed_relationship(&db, two_org_coach, coach, org_a).await,
            seed_relationship(&db, two_org_coach, wrong_org_coachee, org_b).await,
            seed_relationship(&db, two_org_coach, bystander, org_b).await,
        ];

        let mut agreed_grants = 0;
        for user_id in [
            coach,
            removed_coachee,
            org_admin,
            bystander,
            wrong_org_coachee,
            two_org_coach,
        ] {
            let user = load_user(&db, user_id).await;
            let visible = resolve_visible_relationship_ids(&db, &visibility_for(&user), None, None)
                .await
                .expect("visibility resolves")
                .expect("a non-super-admin always gets an explicit set");

            for relationship in &relationships {
                let granted = relationship.is_participant_and_member(&user);
                assert_eq!(
                    visible.contains(&relationship.id),
                    granted,
                    "search and direct access disagree for user {user_id} on relationship {} \
                     (org {}, coach {}, coachee {})",
                    relationship.id,
                    relationship.organization_id,
                    relationship.coach_id,
                    relationship.coachee_id,
                );
                agreed_grants += usize::from(granted);
            }
        }

        // Guards against a matrix that agrees only because nobody sees anything:
        // the coach on two A relationships, the org admin on one, the two-org coach
        // on all three, and the wrong-org coachee on its B relationship only.
        assert_eq!(agreed_grants, 7);
    })
    .await;
}

/// Super admins deliberately skip `visible_to` and search everything, while
/// `is_participant_and_member` still requires them to participate. Pinned here so the
/// divergence stays a decision rather than an accident.
#[tokio::test]
async fn a_super_admin_searches_every_relationship_unrestricted() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let super_admin = seed_user(&db).await;
        seed_role(&db, super_admin, Role::SuperAdmin, None).await;
        let user = load_user(&db, super_admin).await;

        let visible = resolve_visible_relationship_ids(&db, &visibility_for(&user), None, None)
            .await
            .expect("visibility resolves");

        assert_eq!(visible, None);
    })
    .await;
}

/// The relationship ids `user_id` may search under the two filters, sorted.
async fn visible_under(
    db: &DatabaseConnection,
    user_id: Id,
    organization_id: Option<Id>,
    relationship_id: Option<Id>,
) -> Option<Vec<Id>> {
    let user = load_user(db, user_id).await;
    let visibility = visibility_for(&user);
    resolve_visible_relationship_ids(db, &visibility, organization_id, relationship_id)
        .await
        .expect("visibility resolves")
        .map(|mut ids| {
            ids.sort();
            ids
        })
}

fn sorted<const N: usize>(mut ids: [Id; N]) -> Option<Vec<Id>> {
    ids.sort();
    Some(ids.to_vec())
}

/// SRCH-07
#[tokio::test]
async fn a_members_filters_narrow_but_never_widen_what_they_search() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);
        let coach = seed_user(&db).await;
        let (first, second) = (seed_user(&db).await, seed_user(&db).await);
        seed_role(&db, coach, Role::User, Some(org_a)).await;
        let with_first = seed_relationship(&db, coach, first, org_a).await.id;
        let with_second = seed_relationship(&db, coach, second, org_a).await.id;
        // In the coach's organization, but not the coach's.
        let of_others = seed_relationship(&db, first, second, org_a).await.id;
        // The coach's, but in an organization where the coach holds no role.
        let in_b = seed_relationship(&db, coach, first, org_b).await.id;

        for (organization, relationship, expected) in [
            (None, None, sorted([with_first, with_second])),
            (Some(org_a), None, sorted([with_first, with_second])),
            (None, Some(with_first), sorted([with_first])),
            (Some(org_a), Some(with_first), sorted([with_first])),
            (None, Some(of_others), sorted([])),
            (Some(org_a), Some(of_others), sorted([])),
            (None, Some(in_b), sorted([])),
            (Some(org_b), None, sorted([])),
            (Some(org_b), Some(with_first), sorted([])),
        ] {
            assert_eq!(
                visible_under(&db, coach, organization, relationship).await,
                expected,
                "organization {organization:?}, relationship {relationship:?}"
            );
        }
    })
    .await;
}

/// SRCH-09
#[tokio::test]
async fn a_super_admins_filters_narrow_an_otherwise_unrestricted_search() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);
        let super_admin = seed_user(&db).await;
        seed_role(&db, super_admin, Role::SuperAdmin, None).await;
        let (coach, coachee) = (seed_user(&db).await, seed_user(&db).await);
        let first_in_a = seed_relationship(&db, coach, coachee, org_a).await.id;
        let second_in_a = seed_relationship(&db, coachee, coach, org_a).await.id;
        let in_b = seed_relationship(&db, coach, coachee, org_b).await.id;

        for (organization, relationship, expected) in [
            (Some(org_a), None, sorted([first_in_a, second_in_a])),
            (Some(org_b), None, sorted([in_b])),
            (Some(org_a), Some(first_in_a), sorted([first_in_a])),
            (Some(org_b), Some(first_in_a), sorted([])),
            (Some(org_a), Some(in_b), sorted([])),
        ] {
            assert_eq!(
                visible_under(&db, super_admin, organization, relationship).await,
                expected,
                "organization {organization:?}, relationship {relationship:?}"
            );
        }
    })
    .await;
}

// --- People and organizations: name-prefix matching --------------------------
// Who may find whom is pinned by the route tests (SRCH-12 to SRCH-16); these pin
// how matches rank, page and report memberships.

/// A search of `types` for `q`, one page of `limit`.
fn spec(q: &str, types: Vec<HitType>, limit: u16, cursor: Option<Cursor>) -> Spec {
    Spec {
        q_raw: q.to_string(),
        query: q.trim().to_string(),
        types,
        coaching_relationship_id: None,
        filters: Filters::default(),
        limit,
        cursor,
    }
}

async fn search_as(db: &DatabaseConnection, viewer: &Visibility, spec: Spec) -> Results {
    search(db, viewer, spec).await.expect("the search runs")
}

/// A fresh super admin's visibility.
async fn super_admin(db: &DatabaseConnection) -> Visibility {
    let id = seed_user(db).await;
    seed_role(db, id, Role::SuperAdmin, None).await;
    visibility_for(&load_user(db, id).await)
}

async fn person(db: &DatabaseConnection, first: &str, last: &str, email: &str) -> Id {
    seed_user_as(db, Id::new_v4(), email.to_string(), (first, last), None).await
}

fn ids(results: &Results) -> Vec<Id> {
    results.hits.iter().map(|h| h.core().id).collect()
}

#[tokio::test]
async fn people_rank_by_how_well_their_name_matches() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let display_named = person(&db, "Bob", "Ross", "bob@names.test").await;
        users::ActiveModel {
            id: Set(display_named),
            display_name: Set(Some("Jane".to_string())),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("the display name is set");
        let full_name_prefix = person(&db, "Jane", "Doe", "jdoe@names.test").await;
        let word_prefix = person(&db, "Kathryn", "Janeway", "kj@names.test").await;
        let email_only = person(&db, "Rob", "Ross", "jane.r@names.test").await;
        person(&db, "Bob", "Smith", "bob.smith@names.test").await;

        let results = search_as(&db, &viewer, spec("jane", vec![HitType::User], 25, None)).await;

        assert_eq!(
            ids(&results),
            vec![display_named, full_name_prefix, word_prefix, email_only]
        );
        assert_eq!(
            results
                .hits
                .iter()
                .map(|h| h.core().score)
                .collect::<Vec<_>>(),
            vec![1.0, 0.95, 0.9, 0.85]
        );
        assert_eq!(results.hits[0].core().title, "Jane");
        assert_eq!(results.hits[1].core().title, "Jane Doe");
    })
    .await;
}

#[tokio::test]
async fn every_term_must_match_and_wildcards_match_literally() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let jane_doe = person(&db, "Jane", "Doe", "jane@terms.test").await;
        person(&db, "Jane", "Smith", "smith@terms.test").await;
        let discounted = person(&db, "Ann", "Half_off 50%", "ann@terms.test").await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move { ids(&search_as(db, viewer, spec(q, vec![HitType::User], 25, None)).await) }
        };

        assert_eq!(find("jane do").await, vec![jane_doe]);
        assert_eq!(find("jane@terms.test").await, vec![jane_doe]);
        assert_eq!(find("50%").await, vec![discounted]);
        assert_eq!(find("half_").await, vec![discounted]);
        // `_` and `%` are literal, so these match nobody rather than everybody.
        assert_eq!(find("5%").await, Vec::<Id>::new());
        assert_eq!(find("ha_f").await, Vec::<Id>::new());
    })
    .await;
}

#[tokio::test]
async fn a_word_starts_after_a_hyphen_or_apostrophe_but_not_inside_an_email() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let hyphen = person(&db, "Anna", "Smith-Jones", "anna@wordbreak.zzz").await;
        let apostrophe = person(&db, "Sean", "O'Brien", "sean-patrick@wordbreak.zzz").await;
        let slug = organization(&db, "Partners", "acme-partners", false).await;

        let find = |q: &'static str, hit_type| {
            let (db, viewer) = (&db, &viewer);
            async move { ids(&search_as(db, viewer, spec(q, vec![hit_type], 25, None)).await) }
        };

        assert_eq!(find("jones", HitType::User).await, vec![hyphen]);
        assert_eq!(find("smith-jo", HitType::User).await, vec![hyphen]);
        assert_eq!(find("brien", HitType::User).await, vec![apostrophe]);
        assert_eq!(find("o'brien", HitType::User).await, vec![apostrophe]);
        assert_eq!(find("patrick", HitType::User).await, vec![apostrophe]);
        // The parts of an email's domain start no word.
        assert_eq!(find("wordbreak", HitType::User).await, Vec::<Id>::new());
        assert_eq!(find("zzz", HitType::User).await, Vec::<Id>::new());
        // A slug's later parts do.
        assert_eq!(find("acme", HitType::Organization).await, vec![slug]);
    })
    .await;
}

#[tokio::test]
async fn a_hyphenated_email_domain_starts_no_word_but_the_address_is_still_found() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let jane = person(&db, "Jane", "Doe", "jane@acme-corp.zzz").await;
        let sean = person(&db, "Sean", "Roe", "sean-patrick@acme-corp.zzz").await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move { ids(&search_as(db, viewer, spec(q, vec![HitType::User], 25, None)).await) }
        };

        // The part of the domain after its hyphen starts no word.
        assert_eq!(find("corp").await, Vec::<Id>::new());
        assert_eq!(find("corp.zzz").await, Vec::<Id>::new());
        // A hyphen before the `@` still does.
        assert_eq!(find("patrick").await, vec![sean]);
        // The address is found whole and as it is typed.
        assert_eq!(find("jane@acme-corp.zzz").await, vec![jane]);
        assert_eq!(find("jane@acme-c").await, vec![jane]);
        assert_eq!(find("sean-patrick@acme-corp.zzz").await, vec![sean]);
        assert_eq!(find("SEAN-PATRICK@ACME-CO").await, vec![sean]);
    })
    .await;
}

#[tokio::test]
async fn a_name_is_found_as_it_is_stored_whatever_the_databases_case_folding() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let accented = person(&db, "\u{c9}lodie", "Martin", "elodie@fold.zzz").await;
        let plain = person(&db, "Jane", "Folded", "jane@fold.zzz").await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move { ids(&search_as(db, viewer, spec(q, vec![HitType::User], 25, None)).await) }
        };

        assert_eq!(find("JANE fold").await, vec![plain]);
        // SQLite's LOWER leaves `É` alone, as Postgres does under a C locale.
        // Folding the query in Rust instead would make this name unfindable.
        assert_eq!(find("\u{c9}lod").await, vec![accented]);
        assert_eq!(find("\u{c9}lodie Martin").await, vec![accented]);
    })
    .await;
}

#[tokio::test]
async fn a_blank_or_padded_name_part_still_matches_exactly() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let no_last = person(&db, "Zelda", "", "a@blank.zzz").await;
        let no_first = person(&db, "", "Yarrow", "b@blank.zzz").await;
        let padded = person(&db, "Xavier ", " Quill", "c@blank.zzz").await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move {
                search_as(db, viewer, spec(q, vec![HitType::User], 25, None))
                    .await
                    .hits
                    .iter()
                    .map(|h| (h.core().id, h.core().score))
                    .collect::<Vec<_>>()
            }
        };

        assert_eq!(find("zelda").await, vec![(no_last, 1.0)]);
        assert_eq!(find("yarrow").await, vec![(no_first, 1.0)]);
        assert_eq!(find("xavier quill").await, vec![(padded, 1.0)]);
    })
    .await;
}

#[tokio::test]
async fn or_finds_either_person_and_an_excluded_word_is_ignored() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let jane = person(&db, "Jane", "Doe", "jd@either.zzz").await;
        let bob = person(&db, "Bobby", "Stone", "bs@either.zzz").await;
        person(&db, "Carl", "Unrelated", "cu@either.zzz").await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move {
                search_as(db, viewer, spec(q, vec![HitType::User], 25, None))
                    .await
                    .hits
                    .iter()
                    .map(|h| (h.core().id, h.core().score))
                    .collect::<Vec<_>>()
            }
        };

        // Each person scores by the alternative that found them.
        assert_eq!(
            find("jane doe OR bob").await,
            vec![(jane, 1.0), (bob, 0.95)]
        );
        assert_eq!(find("jane -doe").await, vec![(jane, 0.95)]);
        assert_eq!(find("-jane").await, vec![]);
        // Inside quotes `or` is a required word and `-doe` is not an exclusion.
        assert_eq!(find("\"jane or bob\"").await, vec![]);
        assert_eq!(find("\"jane -doe\"").await, vec![(jane, 0.9)]);
    })
    .await;
}

#[tokio::test]
async fn people_page_without_repeating_or_skipping() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let mut everyone = vec![
            person(&db, "Pat", "One", "one@paging.test").await,
            person(&db, "Pat", "Two", "two@paging.test").await,
            person(&db, "Pat", "Three", "three@paging.test").await,
        ];

        let first = search_as(&db, &viewer, spec("pat", vec![HitType::User], 2, None)).await;
        let cursor = Cursor::decode(first.next_cursor.as_deref().expect("a second page"))
            .expect("the cursor decodes");
        let second = search_as(
            &db,
            &viewer,
            spec("pat", vec![HitType::User], 2, Some(cursor)),
        )
        .await;

        assert_eq!(first.hits.len(), 2);
        assert_eq!(second.next_cursor, None);
        let mut paged = [ids(&first), ids(&second)].concat();
        paged.sort();
        everyone.sort();
        assert_eq!(paged, everyone);
    })
    .await;
}

#[tokio::test]
async fn a_hit_lists_only_the_memberships_the_caller_administers() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);
        let admin = seed_user(&db).await;
        seed_role(&db, admin, Role::Admin, Some(org_a)).await;
        let member = person(&db, "Morgan", "Both", "morgan@orgs.test").await;
        seed_role(&db, member, Role::User, Some(org_a)).await;
        seed_role(&db, member, Role::User, Some(org_b)).await;

        let organization_ids = |results: Results| match results.hits.as_slice() {
            [Hit::User(hit)] => hit.organization_ids.clone(),
            hits => panic!("expected one person, got {hits:?}"),
        };
        let as_admin = visibility_for(&load_user(&db, admin).await);
        let as_super = super_admin(&db).await;
        let query = || spec("morgan", vec![HitType::User], 25, None);

        assert_eq!(
            organization_ids(search_as(&db, &as_admin, query()).await),
            vec![org_a]
        );
        let mut both = vec![org_a, org_b];
        both.sort();
        assert_eq!(
            organization_ids(search_as(&db, &as_super, query()).await),
            both
        );
    })
    .await;
}

/// Archiving freezes an organization's writes, not its reads: the member list
/// still serves its members, so people search does too.
#[tokio::test]
async fn members_of_an_archived_organization_are_still_found() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let archived = organization(&db, "Closed Shop", "closed-shop", true).await;
        let admin = seed_user(&db).await;
        seed_role(&db, admin, Role::Admin, Some(archived)).await;
        let member = person(&db, "Dana", "Former", "dana@closed.zzz").await;
        seed_role(&db, member, Role::User, Some(archived)).await;
        let as_admin = visibility_for(&load_user(&db, admin).await);

        let results = search_as(&db, &as_admin, spec("dana", vec![HitType::User], 25, None)).await;

        match results.hits.as_slice() {
            [Hit::User(hit)] => {
                assert_eq!(hit.core.id, member);
                assert_eq!(hit.organization_ids, vec![archived]);
            }
            hits => panic!("expected one person, got {hits:?}"),
        }
    })
    .await;
}

#[tokio::test]
async fn an_organization_filter_narrows_to_one_administered_organization() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);
        let admin = seed_user(&db).await;
        seed_role(&db, admin, Role::Admin, Some(org_a)).await;
        let both = person(&db, "Morgan", "Both", "morgan@orgs.test").await;
        seed_role(&db, both, Role::User, Some(org_a)).await;
        seed_role(&db, both, Role::User, Some(org_b)).await;
        let only_b = person(&db, "Morgan", "Elsewhere", "elsewhere@orgs.test").await;
        seed_role(&db, only_b, Role::User, Some(org_b)).await;

        let as_admin = visibility_for(&load_user(&db, admin).await);
        let as_super = super_admin(&db).await;
        let within = |org| Spec {
            filters: Filters {
                organization_id: Some(org),
                ..Filters::default()
            },
            ..spec("morgan", vec![HitType::User], 25, None)
        };
        let found = |results: Results| ids(&results).into_iter().collect::<BTreeSet<Id>>();

        assert_eq!(
            found(search_as(&db, &as_admin, within(org_a)).await),
            BTreeSet::from([both])
        );
        // Not "the members of org_a who are also in org_b": no one at all.
        assert_eq!(
            found(search_as(&db, &as_admin, within(org_b)).await),
            BTreeSet::new()
        );
        assert_eq!(
            found(search_as(&db, &as_super, within(org_b)).await),
            BTreeSet::from([both, only_b])
        );
    })
    .await;
}

#[tokio::test]
async fn a_search_scoped_to_relationship_content_finds_no_people_or_organizations() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        person(&db, "Morgan", "Scoped", "morgan@scoped.test").await;
        organization(&db, "Morgan Partners", "morgan-partners", false).await;
        let org = seed_organization(&db).await;

        let people_and_orgs = || {
            spec(
                "morgan",
                vec![HitType::Organization, HitType::User],
                25,
                None,
            )
        };
        let scoped = |narrow: fn(&mut Spec)| {
            let mut spec = people_and_orgs();
            narrow(&mut spec);
            spec
        };
        let count = |spec| {
            let (db, viewer) = (&db, &viewer);
            async move { search_as(db, viewer, spec).await.hits.len() }
        };

        assert_eq!(count(people_and_orgs()).await, 2);
        // An organization or date filter still applies to them.
        let mut by_org = people_and_orgs();
        by_org.filters.organization_id = Some(org);
        assert_eq!(count(by_org).await, 0);

        let content_scopes: [fn(&mut Spec); 7] = [
            |s| s.coaching_relationship_id = Some(Id::new_v4()),
            |s| s.filters.coaching_session_id = Some(Id::new_v4()),
            |s| s.filters.goal_id = Some(Id::new_v4()),
            |s| s.filters.goal_filter = GoalFilter::Linked,
            |s| s.filters.user_id = Some(Id::new_v4()),
            |s| s.filters.status = Some(Status::InProgress),
            |s| s.filters.topic_status = Some(TopicStatus::Open),
        ];
        for (i, narrow) in content_scopes.into_iter().enumerate() {
            assert_eq!(count(scoped(narrow)).await, 0, "scope {i}");
        }
    })
    .await;
}

async fn organization(db: &DatabaseConnection, name: &str, slug: &str, archived: bool) -> Id {
    let now = Utc::now();
    organizations::ActiveModel {
        id: Set(Id::new_v4()),
        name: Set(name.to_string()),
        logo: Set(None),
        slug: Set(slug.to_string()),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        archived_at: Set(archived.then(|| now.into())),
        archived_by: Set(None),
    }
    .insert(db)
    .await
    .expect("the organization is seeded")
    .id
}

#[tokio::test]
async fn active_organizations_rank_by_how_well_their_name_matches() {
    within_time_limit(async {
        let db = sqlite::database().await;
        let viewer = super_admin(&db).await;
        let exact = organization(&db, "Acme", "acme", false).await;
        let prefix = organization(&db, "Acme Corporation", "acme-corp", false).await;
        let word = organization(&db, "Big Acme", "big-acme", false).await;
        organization(&db, "Acme Archive", "acme-archive", true).await;

        let find = |q: &'static str| {
            let (db, viewer) = (&db, &viewer);
            async move {
                search_as(db, viewer, spec(q, vec![HitType::Organization], 25, None)).await
            }
        };

        let acme = find("acme").await;
        assert_eq!(ids(&acme), vec![exact, prefix, word]);
        assert_eq!(acme.hits[1].core().title, "Acme Corporation");
        assert_eq!(ids(&find("corp").await), vec![prefix]);
    })
    .await;
}
