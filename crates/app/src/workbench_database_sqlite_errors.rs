//! Actionable messages for the SQLite failures people run into most often.

use database::SqliteErrorCode as ErrorCode;

use crate::i18n::{t, tf};

/// The message shown for a native SQLite failure. Common file and locking problems say what to do;
/// anything else keeps SQLite's own wording, which names the failing statement or object.
pub(super) fn message(error: &database::Error) -> String {
    if let database::Error::TimedOut(seconds) = error {
        return tf("The query reached its {} second limit.", &[seconds]);
    }
    let text = match error.sqlite_code() {
        Some(ErrorCode::NotADatabase) => t("This file is not a SQLite database, or it is encrypted."),
        Some(ErrorCode::CannotOpen) => t("SQLite cannot open this file. Check that it still exists and that you can read it."),
        Some(ErrorCode::PermissionDenied) => t("You do not have permission to read this SQLite file."),
        Some(ErrorCode::ReadOnly) => t("The SQLite file is read-only. Check its permissions, or open a copy you can change."),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => t("Another program is using the SQLite file. Try again when it finishes."),
        Some(ErrorCode::DatabaseCorrupt) => t("The SQLite file is damaged. Recover what it holds into a copy before reading it."),
        _ => return error.to_string(),
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(code: ErrorCode) -> database::Error {
        let extended = match code {
            ErrorCode::NotADatabase => 26,
            ErrorCode::CannotOpen => 14,
            ErrorCode::ReadOnly => 8,
            ErrorCode::DatabaseBusy => 5,
            ErrorCode::DatabaseLocked => 6,
            _ => 1,
        };
        database::Error::Sqlite(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error { code, extended_code: extended }, None))
    }

    #[test]
    fn common_sqlite_failures_say_what_to_do() {
        assert_eq!(message(&failure(ErrorCode::NotADatabase)), "This file is not a SQLite database, or it is encrypted.");
        assert!(message(&failure(ErrorCode::CannotOpen)).starts_with("SQLite cannot open this file."));
        assert!(message(&failure(ErrorCode::ReadOnly)).starts_with("The SQLite file is read-only."));
        assert_eq!(message(&failure(ErrorCode::DatabaseBusy)), message(&failure(ErrorCode::DatabaseLocked)));
        assert_eq!(message(&database::Error::TimedOut(300)), "The query reached its 300 second limit.");
    }

    #[test]
    fn other_failures_keep_their_own_detail() {
        assert_eq!(message(&database::Error::InvalidQuery), database::Error::InvalidQuery.to_string());
        let syntax = database::Error::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error { code: ErrorCode::Unknown, extended_code: 1 },
            Some("near \"SELEC\": syntax error".into()),
        ));
        assert_eq!(message(&syntax), "near \"SELEC\": syntax error");
    }

    #[test]
    fn a_real_non_database_file_is_named_as_such() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"plain text that is long enough to fill a SQLite header page check, surely").unwrap();
        let error = database::sqlite_relations(file.path()).unwrap_err();
        assert_eq!(message(&error), "This file is not a SQLite database, or it is encrypted.");
    }
}
