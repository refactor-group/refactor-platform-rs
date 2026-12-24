//! The email telling a user an administrator added them to an organization.

use super::{templates, Addressee, Email, Person};
use crate::users::Role;

/// The recipient, who already has an account, was given a role in an organization by one of
/// its administrators.
#[derive(Clone, PartialEq, Eq)]
pub struct AddedToOrganization {
    pub recipient: Person,
    /// The administrator who added them.
    pub inviter: Person,
    pub organization_name: String,
    pub membership: Membership,
    /// Whether they now belong to more than one organization, so must pick this one to see it.
    pub several_organizations: bool,
    pub url: String,
}

/// The role the recipient was given, as the copy names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    Member,
    Admin,
}

impl Membership {
    /// The role with its article, for example `an admin`.
    pub fn with_article(self) -> &'static str {
        match self {
            Membership::Member => "a member",
            Membership::Admin => "an admin",
        }
    }
}

impl From<Role> for Membership {
    /// An organization grants no `SuperAdmin`, so it reads as a member.
    fn from(role: Role) -> Self {
        match role {
            Role::Admin => Membership::Admin,
            Role::User | Role::SuperAdmin => Membership::Member,
        }
    }
}

templates!(
    AddedToOrganization,
    "email/added_to_organization.html",
    "email/added_to_organization.txt"
);

impl Email for AddedToOrganization {
    const KIND: &'static str = "added_to_organization";

    fn addressee(&self) -> Addressee<'_> {
        Addressee {
            recipient: &self.recipient,
            organization_name: &self.organization_name,
        }
    }

    fn reason(&self) -> String {
        format!(
            "you were added to {} on Refactor Coach",
            self.organization_name
        )
    }

    fn subject(&self) -> String {
        format!(
            "{} added you to {}",
            self.inviter.full_name, self.organization_name
        )
    }
}

#[cfg(test)]
#[path = "organization_tests.rs"]
mod tests;
