use super::images::ImageLoad;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Learned {
    window: Option<(String, u64)>,
    images: Option<(String, ImageLoad)>,
    rejects_images: Option<String>,
}

impl Learned {
    pub(crate) fn window(&self, model: &str, stated: Option<u64>) -> Option<u64> {
        for_model(&self.window, model).or(stated)
    }

    pub(crate) fn learn_window(&mut self, model: &str, tokens: u64) {
        self.window = Some((model.to_string(), tokens));
    }

    pub(crate) fn image_limit(&self, model: &str) -> ImageLoad {
        for_model(&self.images, model).unwrap_or(ImageLoad::REQUEST_LIMIT)
    }

    pub(crate) fn shrink_image_limit(&mut self, model: &str, rejected: ImageLoad) -> ImageLoad {
        let limit = self.image_limit(model).min(rejected.halved());
        self.images = Some((model.to_string(), limit));
        limit
    }

    pub(crate) fn rejects_images(&self, model: &str) -> bool {
        self.rejects_images.as_deref() == Some(model)
    }

    pub(crate) fn learn_images_rejected(&mut self, model: &str) {
        self.rejects_images = Some(model.to_string());
    }
}

fn for_model<T: Copy>(learned: &Option<(String, T)>, model: &str) -> Option<T> {
    learned.as_ref().filter(|(m, _)| m == model).map(|(_, value)| *value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_an_overflow_named_beats_the_providers_statement_for_its_model_only() {
        let mut learned = Learned::default();
        let cases: [(&str, Option<u64>, Option<u64>); 2] =
            [("nothing stated", None, None), ("a stated window", Some(1_048_576), Some(1_048_576))];
        for (name, stated, expected) in cases {
            assert_eq!(learned.window("m", stated), expected, "{name}");
        }
        learned.learn_window("m", 131_072);
        assert_eq!(learned.window("m", Some(1_048_576)), Some(131_072));
        assert_eq!(learned.window("m", None), Some(131_072));
        assert_eq!(learned.window("other", Some(64_000)), Some(64_000));
    }

    #[test]
    fn a_rejected_request_halves_the_image_limit_for_its_model_only() {
        let mut learned = Learned::default();
        assert_eq!(learned.image_limit("m"), ImageLoad::REQUEST_LIMIT);

        let rejected = ImageLoad { count: 7, bytes: 9_000 };
        assert_eq!(learned.shrink_image_limit("m", rejected), ImageLoad { count: 3, bytes: 4_500 });
        assert_eq!(learned.image_limit("m"), ImageLoad { count: 3, bytes: 4_500 });
        assert_eq!(learned.image_limit("other"), ImageLoad::REQUEST_LIMIT);

        let one = ImageLoad { count: 1, bytes: 4_000 };
        assert_eq!(learned.shrink_image_limit("m", one), ImageLoad { count: 0, bytes: 2_000 });
        assert_eq!(
            learned.shrink_image_limit("m", ImageLoad { count: 50, bytes: 90_000 }),
            ImageLoad { count: 0, bytes: 2_000 },
            "a learned limit only ever goes down"
        );
    }

    #[test]
    fn a_rejection_of_image_input_is_remembered_for_its_model_only() {
        let mut learned = Learned::default();
        assert!(!learned.rejects_images("m"));
        learned.learn_images_rejected("m");
        assert!(learned.rejects_images("m"));
        assert!(!learned.rejects_images("other"));
    }
}
