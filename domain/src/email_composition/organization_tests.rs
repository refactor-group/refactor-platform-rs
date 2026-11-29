//! What the added-to-organization email says, in every branch that changes its copy.

use super::*;
use crate::test_utils::email_composition::{added_to_organization, bodies, copy};

#[test]
fn added_to_organization_copy() {
    insta::assert_snapshot!(
        "added_to_organization_member",
        copy(&added_to_organization())
    );
    insta::assert_snapshot!(
        "added_to_organization_admin_in_several_organizations",
        copy(&AddedToOrganization {
            membership: Membership::Admin,
            several_organizations: true,
            ..added_to_organization()
        })
    );
}

#[test]
fn the_role_is_named_with_its_article() {
    for (role, named) in [
        (Role::User, "as a member."),
        (Role::Admin, "as an admin."),
        (Role::SuperAdmin, "as a member."),
    ] {
        let (html, text) = bodies(&AddedToOrganization {
            membership: role.into(),
            ..added_to_organization()
        });

        assert!(html.contains(named), "{role:?}: {html}");
        assert!(text.contains(named), "{role:?}: {text}");
    }
}

#[test]
fn the_switcher_is_named_only_for_a_member_of_several_organizations() {
    for several_organizations in [true, false] {
        let (html, text) = bodies(&AddedToOrganization {
            several_organizations,
            ..added_to_organization()
        });
        let switcher = "Sign in as usual and pick Acme Corp from the organization switcher.";

        assert_eq!(html.contains(switcher), several_organizations, "{html}");
        assert_eq!(text.contains(switcher), several_organizations, "{text}");
        assert_eq!(
            text.contains("Sign in as usual.\n"),
            !several_organizations,
            "{text}"
        );
    }
}
