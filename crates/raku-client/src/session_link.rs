//! Stable links to sessions in this app's data directory.

use uuid::Uuid;

pub fn url(session_id: Uuid) -> String {
    format!("{}://session/{session_id}", crate::identity::URL_SCHEME)
}

pub fn message_url(session_id: Uuid, message_id: Uuid) -> String {
    format!("{}/message/{message_id}", url(session_id))
}

/// URL launches can target a message. A message link pasted in the composer
/// must remain literal text, never attach the entire conversation.
pub fn destination(text: &str) -> Option<(Uuid, Option<Uuid>)> {
    fn canonical(value: &str) -> Option<Uuid> {
        let id = Uuid::parse_str(value).ok()?;
        (id.to_string() == value).then_some(id)
    }
    let prefix = format!("{}://session/", crate::identity::URL_SCHEME);
    let path = text.trim().strip_prefix(&prefix)?;
    if let Some((session, message)) = path.split_once("/message/") {
        Some((canonical(session)?, Some(canonical(message)?)))
    } else {
        Some((canonical(path)?, None))
    }
}

pub fn session_id(text: &str) -> Option<Uuid> {
    let (id, message) = destination(text)?;
    message.is_none().then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_destinations_do_not_become_session_attachments() {
        let (task, message) = (Uuid::new_v4(), Uuid::new_v4());
        let link = message_url(task, message);
        assert_eq!(destination(&link), Some((task, Some(message))));
        assert_eq!(destination(&url(task)), Some((task, None)));
        assert_eq!(session_id(&link), None);
        for invalid in [
            format!("{link}/"),
            format!("{link}?q=x"),
            format!("{link}#extra"),
            format!("{}//message/{message}", url(task)),
            link.replace("://session/", "://task/"),
        ] {
            assert!(destination(&invalid).is_none());
        }
    }

    #[test]
    fn session_links_round_trip_without_accepting_other_content() {
        let id = Uuid::new_v4();
        let link = url(id);
        assert_eq!(session_id(&link), Some(id));
        assert_eq!(session_id(&format!(" \n{link}\r\n")), Some(id));
        for text in [
            format!("see {link}"),
            format!("[Session]({link})"),
            format!("{link}/"),
            format!("{link}?title=test"),
            format!("{link}#fragment"),
            format!("{link}\n{link}"),
            link.replace("://session/", "://project/"),
            link.replace(&id.to_string(), "invalid"),
            link.replacen(crate::identity::URL_SCHEME, "https", 1),
        ] {
            assert_eq!(session_id(&text), None, "{text}");
        }
    }
}
