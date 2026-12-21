//! What the welcome email says, for each way its sessions are named, what the password reset
//! email says, and how a link's lifetime reads.

use super::*;
use crate::test_utils::email_composition::{bodies, copy, password_reset, welcome};

#[test]
fn welcome_copy() {
    insta::assert_snapshot!("welcome_coaching", copy(&welcome()));
    insta::assert_snapshot!(
        "welcome_mixed_or_none",
        copy(&Welcome {
            session_label: "session",
            session_label_plural: "sessions",
            ..welcome()
        })
    );
    insta::assert_snapshot!(
        "welcome_to_sign_in",
        copy(&Welcome {
            url: "https://app.example.com/dashboard".into(),
            expires_in: None,
            ..welcome()
        })
    );
}

#[test]
fn the_html_names_the_inviter_lists_the_steps_and_links_the_setup_page() {
    let (html, _) = bodies(&welcome());

    for part in [
        "<strong>Alex Smith</strong> invited you to join Acme Corp",
        "<ol>\n<li>Set your password.</li>",
        "your upcoming coaching sessions, goals and open action items.</li>\n</ol>",
        r#"href="https://app.example.com/setup/raw-token">Finish setting up my account</a>"#,
        r#"<p class="secondary">This link works once and expires in 3 days."#,
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
}

#[test]
fn password_reset_copy() {
    insta::assert_snapshot!("password_reset", copy(&password_reset()));
}

#[test]
fn the_password_reset_html_links_the_reset_page_and_sets_the_caveats_apart() {
    let (html, _) = bodies(&password_reset());

    for part in [
        r#"href="https://app.example.com/reset-password/raw-token">Reset my password</a>"#,
        r#"<p class="secondary">This link works once and expires 30 minutes after you asked for it."#,
        r#"<p class="secondary">Didn't ask for this? You can ignore this email."#,
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
}

#[test]
fn a_lifetime_reads_in_its_largest_whole_unit() {
    for (seconds, words) in [
        (259_200, "3 days"),
        (86_400, "1 day"),
        (90_000, "25 hours"),
        (3_600, "1 hour"),
        (7_200, "2 hours"),
        (5_400, "90 minutes"),
        (300, "5 minutes"),
        (61, "2 minutes"),
        (60, "1 minute"),
    ] {
        assert_eq!(expires_in(seconds), words, "{seconds}");
    }
}
