use std::borrow::Cow;
use std::sync::Arc;

use super::container::History;
use super::message::{Message, UserMessage, UserPart};
use crate::agent::image::{
    human_bytes, removed_placeholder, ImageData, MAX_REQUEST_IMAGES, MAX_REQUEST_IMAGE_BYTES,
};

const IMAGE_REJECTED_PLACEHOLDER: &str = "[image not sent: this model rejected image input]";

const REQUEST_SIZE_REASON: &str = "request_size";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ImageLoad {
    pub(crate) count: usize,
    pub(crate) bytes: usize,
}

impl ImageLoad {
    pub(crate) const REQUEST_LIMIT: Self =
        Self { count: MAX_REQUEST_IMAGES, bytes: MAX_REQUEST_IMAGE_BYTES };

    pub(crate) fn halved(self) -> Self {
        Self { count: self.count / 2, bytes: self.bytes / 2 }
    }

    pub(crate) fn min(self, other: Self) -> Self {
        Self { count: self.count.min(other.count), bytes: self.bytes.min(other.bytes) }
    }

    pub(crate) fn fits(self, limit: Self) -> bool {
        self.count <= limit.count && self.bytes <= limit.bytes
    }

    pub(crate) fn plus(self, bytes: usize) -> Self {
        Self { count: self.count + 1, bytes: self.bytes.saturating_add(bytes) }
    }
}

fn image_name(image: &ImageData) -> String {
    let decoded = image.data.trim_end_matches('=').len() * 3 / 4;
    format!("{} image of {}", image.media_type.extension(), human_bytes(decoded))
}

fn user_images(messages: &[Arc<Message>]) -> impl DoubleEndedIterator<Item = &ImageData> {
    messages
        .iter()
        .flat_map(|message| match &**message {
            Message::User(user) => user.parts.as_slice(),
            Message::Reply(_) => &[],
        })
        .filter_map(|part| match part {
            UserPart::Image(image) => Some(image),
            _ => None,
        })
}

fn replace_images(
    message: &Message,
    mut replace: impl FnMut(&ImageData) -> Option<String>,
) -> Option<Message> {
    let Message::User(user) = message else { return None };
    let mut parts: Option<Vec<UserPart>> = None;
    for (at, part) in user.parts.iter().enumerate() {
        let UserPart::Image(image) = part else { continue };
        if let Some(text) = replace(image) {
            parts.get_or_insert_with(|| user.parts.clone())[at] = UserPart::Text(text);
        }
    }
    parts.map(|parts| Message::User(UserMessage { author: user.author, parts }))
}

pub(crate) fn images_in(messages: &[Arc<Message>]) -> ImageLoad {
    user_images(messages).fold(ImageLoad::default(), |load, image| load.plus(image.data.len()))
}

pub(crate) fn request_view(messages: &[Arc<Message>], limit: ImageLoad) -> Cow<'_, [Arc<Message>]> {
    let mut kept = ImageLoad::default();
    let mut newest_kept = 0usize;
    for image in user_images(messages).rev() {
        let next = kept.plus(image.data.len());
        if !next.fits(limit) {
            break;
        }
        kept = next;
        newest_kept += 1;
    }
    let mut left_out = user_images(messages).count() - newest_kept;
    if left_out == 0 {
        return Cow::Borrowed(messages);
    }
    let mut leave_out = |image: &ImageData| {
        (left_out > 0).then(|| {
            left_out -= 1;
            removed_placeholder(&image_name(image), REQUEST_SIZE_REASON)
        })
    };
    let view = messages
        .iter()
        .map(|message| {
            replace_images(message, &mut leave_out).map_or_else(|| Arc::clone(message), Arc::new)
        })
        .collect();
    Cow::Owned(view)
}

pub(crate) fn strip_images(history: &mut History) -> usize {
    let mut stripped = 0usize;
    history.edit(|message| {
        replace_images(message, |_| {
            stripped += 1;
            Some(IMAGE_REJECTED_PLACEHOLDER.to_owned())
        })
    });
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::history::Reply;

    fn image(data: &str) -> UserPart {
        UserPart::Image(ImageData {
            media_type: crate::agent::image::ImageMediaType::Png,
            data: data.to_string(),
            width: 1,
            height: 1,
            bytes: data.len() * 3 / 4,
            name: "shot.png".into(),
        })
    }

    fn user(parts: Vec<UserPart>) -> Arc<Message> {
        Arc::new(Message::User(UserMessage { author: crate::agent::history::Author::User, parts }))
    }

    fn data_of(part: &UserPart) -> Option<&str> {
        match part {
            UserPart::Image(image) => Some(&image.data),
            _ => None,
        }
    }

    fn seen() -> Arc<Message> {
        Arc::new(Message::Reply(Reply::said("m", "seen")))
    }

    fn gallery() -> Vec<Arc<Message>> {
        vec![
            user(vec![UserPart::Text("look".into()), image(&"a".repeat(5_000))]),
            seen(),
            user(vec![image(&"b".repeat(100)), image(&"c".repeat(100))]),
            seen(),
            user(vec![image(&"d".repeat(200))]),
        ]
    }

    fn parts(view: &[Arc<Message>]) -> Vec<UserPart> {
        view.iter()
            .flat_map(|message| match &**message {
                Message::User(user) => user.parts.clone(),
                Message::Reply(_) => Vec::new(),
            })
            .collect()
    }

    fn sent(view: &[Arc<Message>]) -> Vec<char> {
        parts(view)
            .iter()
            .filter_map(|part| data_of(part).and_then(|data| data.chars().next()))
            .collect()
    }

    #[test]
    fn a_request_keeps_the_newest_images_that_fit_and_names_each_one_it_leaves_out() {
        let cases: [(&str, ImageLoad, &[char]); 7] = [
            ("the default limit", ImageLoad::REQUEST_LIMIT, &['a', 'b', 'c', 'd']),
            ("a count limit", ImageLoad { count: 2, bytes: usize::MAX }, &['c', 'd']),
            ("a byte limit", ImageLoad { count: 100, bytes: 5_300 }, &['b', 'c', 'd']),
            (
                "an older small image behind a big one",
                ImageLoad { count: 100, bytes: 1_000 },
                &['b', 'c', 'd'],
            ),
            ("a byte limit hit exactly", ImageLoad { count: 100, bytes: 300 }, &['c', 'd']),
            ("the newest image alone too big", ImageLoad { count: 100, bytes: 199 }, &[]),
            ("no images allowed", ImageLoad { count: 0, bytes: usize::MAX }, &[]),
        ];
        let history = gallery();
        for (name, limit, kept) in cases {
            let view = request_view(&history, limit);
            assert_eq!(sent(&view), kept, "{name}");
            let placeholders = parts(&view)
                .iter()
                .filter(|part| matches!(part, UserPart::Text(text) if text.contains("reason=\"request_size\"")))
                .count();
            assert_eq!(placeholders, 4 - kept.len(), "{name}");
        }
    }

    #[test]
    fn a_request_whose_images_all_fit_borrows_the_messages_as_they_are() {
        let history = gallery();
        assert!(matches!(request_view(&history, ImageLoad::REQUEST_LIMIT), Cow::Borrowed(_)));
        let view = request_view(&history, ImageLoad { count: 3, bytes: usize::MAX });
        assert!(Arc::ptr_eq(&view[1], &history[1]), "a message without a left-out image is shared");
        assert!(Arc::ptr_eq(&view[4], &history[4]), "the newest images stay in the shared message");
    }

    #[test]
    fn a_left_out_image_is_named_by_its_kind_and_size() {
        let history = vec![user(vec![image(&"A".repeat(4_096))])];
        let view = request_view(&history, ImageLoad { count: 0, bytes: 0 });
        let Message::User(user) = &*view[0] else { panic!("a user message") };
        let UserPart::Text(text) = &user.parts[0] else { panic!("a placeholder") };
        assert_eq!(text, &removed_placeholder("png image of 3 KiB", "request_size"));
    }

    #[test]
    fn images_in_counts_user_images_and_their_base64_bytes() {
        assert_eq!(images_in(&gallery()), ImageLoad { count: 4, bytes: 5_400 });
        assert_eq!(images_in(&[Arc::new(Message::user("text"))]), ImageLoad::default());
        assert_eq!(ImageLoad::REQUEST_LIMIT, ImageLoad { count: 100, bytes: 30 * 1024 * 1024 });
    }

    #[test]
    fn stripping_rejected_images_replaces_each_with_the_placeholder_in_place() {
        let mut history = History::new();
        for message in gallery() {
            history.push(message);
        }
        assert_eq!(strip_images(&mut history), 4);
        assert_eq!(images_in(history.messages()), ImageLoad::default());
        assert_eq!(history.len(), 5);
        let Message::User(user) = &*history.messages()[2] else { panic!("a user message") };
        let texts: Vec<&str> = user.texts().collect();
        assert_eq!(texts, [IMAGE_REJECTED_PLACEHOLDER; 2]);
        assert_eq!(strip_images(&mut history), 0, "a history without images is left alone");
    }
}
