const SESSION_NOT_SAVED: &str = "This session will not be saved: there is no data directory. Set \
                                 HOME or XDG_DATA_HOME to an absolute path to keep sessions.";

pub(super) fn unrecorded_warning(can_record: bool) -> Option<String> {
    (!can_record).then(|| SESSION_NOT_SAVED.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_session_without_a_data_directory_warns_that_it_will_not_be_saved() {
        assert_eq!(unrecorded_warning(false).as_deref(), Some(SESSION_NOT_SAVED));
        assert_eq!(unrecorded_warning(true), None);
    }
}
