//! The code that `--pair` shows, and what became of it.

use super::{store::CODE_LASTS, Store};
use jetkvm_desktop_pairing::{service::OpenCode, Code};
use std::{
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

/// The last code that was shown, for all who try it.
///
/// The command writes a file, and the service only reads it. Which code has had
/// its tries or its viewer is known here alone, so a restart forgets that.
#[derive(Default)]
pub struct Codes(Mutex<Option<Shown>>);

struct Shown {
    /// What the file had in it. Other content is another code.
    file: String,
    code: OpenCode,
}

impl Codes {
    /// Lets `act` use the code that is valid now. None when there is none.
    pub fn use_valid<T>(&self, store: &Store, act: impl FnOnce(&mut OpenCode) -> T) -> Option<T> {
        // Comes before the look at the file: whoever read an older one would
        // otherwise bring that code back, with all of its tries.
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let file = store.code()?;
        let code = valid_code(&file)?;
        if last.as_ref().is_none_or(|last| last.file != file) {
            let code = OpenCode::new(&code);
            *last = Some(Shown { file, code });
        }
        last.as_mut().map(|last| act(&mut last.code))
    }
}

/// The code in this file, such as `00427183 1861588920`, until its end in seconds
/// of Unix time.
fn valid_code(file: &str) -> Option<Code> {
    let (code, end) = file.trim_end().split_once(' ')?;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let left = end.parse::<u64>().ok()?.checked_sub(now.ok()?.as_secs())?;
    // No command shows one for longer, so the clock was set back.
    let is_valid = (1..=CODE_LASTS.as_secs()).contains(&left);
    is_valid.then(|| code.parse().ok())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn seconds(ahead: i64) -> i64 {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        i64::try_from(now.unwrap().as_secs()).unwrap() + ahead
    }

    #[test]
    fn a_code_is_valid_until_its_end_and_never_for_longer_than_a_command_says() {
        let valid = |file: &str| valid_code(file).map(|code| code.as_str().to_owned());
        let shown = Some("00427183".to_owned());
        assert_eq!(valid(&format!("00427183 {}\n", seconds(100))), shown);
        for wrong in [
            format!("00427183 {}\n", seconds(-1)),
            format!("00427183 {}\n", seconds(200)),
            format!("0042718 {}\n", seconds(100)),
            "00427183\n".into(),
            String::new(),
        ] {
            assert_eq!(valid(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn each_content_of_the_file_is_a_code_of_its_own() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        let codes = Codes::default();
        let current = |codes: &Codes| {
            let last = codes.0.lock().unwrap();
            last.as_ref().map(|last| last.file.clone())
        };
        assert!(codes.use_valid(&store, |_| ()).is_none());

        store.publish(&Code::random()).unwrap();
        codes.use_valid(&store, |_| ()).unwrap();
        let first = current(&codes);
        assert_eq!(first, store.code());

        // One that is over stays known, for a clock that is set back.
        fs::write(folder.path().join("code"), "00427183 1861588\n").unwrap();
        assert!(codes.use_valid(&store, |_| ()).is_none());
        assert_eq!(current(&codes), first);

        store.publish(&Code::random()).unwrap();
        codes.use_valid(&store, |_| ()).unwrap();
        assert_ne!(current(&codes), first);
    }
}
