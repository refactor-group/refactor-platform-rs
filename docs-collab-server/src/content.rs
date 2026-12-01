//! Whether a document holds anything a person wrote.
//!
//! The editor writes its notes into the root XML fragment `default`. Opening a document adds
//! the provider's own bookkeeping roots, and an editor whose text was all deleted leaves empty
//! paragraphs behind; neither is something a person wrote.

use yrs::types::xml::XmlOut;
use yrs::updates::decoder::Decode;
use yrs::{
    BranchID, Doc, Map, MapRef, ReadTxn, Text, Transact, Update, Xml, XmlFragment, XmlFragmentRef,
};

/// The root the editor writes its notes into.
const NOTES: &str = "default";

/// The roots the editor's provider keeps for itself: who edited, and its settings. Its other
/// roots, such as comment threads and saved versions, hold what people wrote.
const BOOKKEEPING: [&str; 2] = ["__tiptapcollab__users", "__tiptapcollab__config"];

/// Whether the document `txn` reads holds nothing a person wrote: its notes are at most blank
/// paragraphs, and every other root but the provider's is empty.
pub fn is_empty(txn: &impl ReadTxn) -> bool {
    txn.root_refs()
        .map(|(name, _)| name)
        .filter(|name| !BOOKKEEPING.contains(name))
        .all(|name| match name {
            NOTES => notes_are_blank(txn),
            other => root_is_empty(txn, other),
        })
}

/// [`is_empty`] for a document's stored state.
pub fn state_is_empty(state: &[u8]) -> Result<bool, yrs::encoding::read::Error> {
    let doc = Doc::new();
    let update = Update::decode_v1(state)?;
    // A state that won't apply is judged as content, never as empty.
    let applied = doc.transact_mut().apply_update(update).is_ok();
    Ok(applied && is_empty(&doc.transact()))
}

fn notes_are_blank(txn: &impl ReadTxn) -> bool {
    let Some(notes) = BranchID::get_root(txn, NOTES) else {
        return true;
    };
    // The child iterator stops at the first item that isn't XML, such as plain text, so a
    // root whose length counts more than its children holds something it didn't show.
    let children: Vec<XmlOut> = XmlFragmentRef::from(notes).children(txn).collect();
    MapRef::from(notes).len(txn) == 0
        && children.len() == notes.len() as usize
        && children
            .into_iter()
            .all(|node| is_blank_paragraph(txn, node))
}

/// A paragraph with no attributes and no text: what an editor leaves once its text is deleted.
fn is_blank_paragraph(txn: &impl ReadTxn, node: XmlOut) -> bool {
    match node {
        XmlOut::Element(paragraph) => {
            // As for the root, a length counting more than the children means a hidden item.
            let children: Vec<XmlOut> = paragraph.children(txn).collect();
            paragraph.tag().as_ref() == "paragraph"
                && paragraph.attributes(txn).next().is_none()
                && children.len() == paragraph.len(txn) as usize
                && children
                    .into_iter()
                    .all(|child| matches!(child, XmlOut::Text(text) if text.len(txn) == 0))
        }
        XmlOut::Fragment(_) | XmlOut::Text(_) => false,
    }
}

fn root_is_empty(txn: &impl ReadTxn, name: &str) -> bool {
    BranchID::get_root(txn, name)
        .is_none_or(|root| root.len() == 0 && MapRef::from(root).len(txn) == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::{Array, ArrayRef, GetString, StateVector, WriteTxn, XmlElementPrelim, XmlTextPrelim};

    /// The stored state of `doc`, as storage holds it.
    fn state(doc: &Doc) -> Vec<u8> {
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
    }

    fn empty(doc: &Doc) -> bool {
        state_is_empty(&state(doc)).expect("the state decodes")
    }

    /// The provider's record of who edited, which every opened document carries.
    fn with_editor_record(doc: &Doc) {
        let mut txn = doc.transact_mut();
        let users = txn.get_or_insert_map("__tiptapcollab__users");
        users.insert(&mut txn, "1", yrs::ArrayPrelim::default());
    }

    /// One paragraph holding `text`, in the notes.
    fn paragraph(doc: &Doc, text: &str) -> yrs::XmlTextRef {
        let mut txn = doc.transact_mut();
        let notes = txn.get_or_insert_xml_fragment(NOTES);
        let paragraph = notes.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
        paragraph.push_back(&mut txn, XmlTextPrelim::new(text))
    }

    #[test]
    fn a_new_document_is_empty() {
        assert!(empty(&Doc::new()));
    }

    #[test]
    fn a_document_only_opened_is_empty() {
        let doc = Doc::new();
        with_editor_record(&doc);
        assert!(empty(&doc));
    }

    #[test]
    fn an_empty_paragraph_is_empty() {
        let doc = Doc::new();
        with_editor_record(&doc);
        paragraph(&doc, "");
        assert!(empty(&doc));
    }

    #[test]
    fn text_typed_then_deleted_is_empty() {
        let doc = Doc::new();
        let text = paragraph(&doc, "draft");
        text.remove_range(&mut doc.transact_mut(), 0, 5);
        assert!(empty(&doc));
    }

    #[test]
    fn text_is_content() {
        let doc = Doc::new();
        with_editor_record(&doc);
        paragraph(&doc, "Agenda");
        assert!(!empty(&doc));
    }

    #[test]
    fn a_paragraph_with_an_attribute_is_content() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let notes = txn.get_or_insert_xml_fragment(NOTES);
            let paragraph = notes.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
            paragraph.insert_attribute(&mut txn, "textAlign", "center");
        }
        assert!(!empty(&doc));
    }

    #[test]
    fn an_element_other_than_a_paragraph_is_content() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let notes = txn.get_or_insert_xml_fragment(NOTES);
            notes.push_back(&mut txn, XmlElementPrelim::empty("image"));
        }
        assert!(!empty(&doc));
    }

    #[test]
    fn plain_text_in_the_notes_root_is_content() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let notes = txn.get_or_insert_text(NOTES);
            notes.insert(&mut txn, 0, "Agenda");
        }
        assert!(!empty(&doc));
    }

    #[test]
    fn an_item_ahead_of_a_paragraphs_text_does_not_hide_it() {
        let doc = Doc::new();
        let text = paragraph(&doc, "Agenda");
        {
            let mut txn = doc.transact_mut();
            let notes = txn.get_or_insert_xml_fragment(NOTES);
            let Some(XmlOut::Element(first)) = notes.get(&txn, 0) else {
                panic!("a paragraph");
            };
            let items: &ArrayRef = first.as_ref();
            items.insert(&mut txn, 0, "hidden");
        }
        assert_eq!(text.get_string(&doc.transact()), "Agenda");
        assert!(!empty(&doc));
    }

    #[test]
    fn a_comment_thread_is_content() {
        let doc = Doc::new();
        with_editor_record(&doc);
        {
            let mut txn = doc.transact_mut();
            let threads = txn.get_or_insert_array("__tiptapcollab__threads");
            threads.push_back(&mut txn, "Can we revisit this?");
        }
        assert!(!empty(&doc));
    }

    #[test]
    fn another_root_with_content_is_content() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let other = txn.get_or_insert_array("comments");
            other.push_back(&mut txn, "note");
        }
        assert!(!empty(&doc));
    }

    #[test]
    fn a_state_that_does_not_decode_is_an_error() {
        assert!(state_is_empty(&[0xff, 0xff, 0xff]).is_err());
    }
}
