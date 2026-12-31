//! The code that `--pair` shows, and what became of it.

use super::{
    store::{unix_time, CODE_LASTS},
    Store,
};
use jetkvm_desktop_pairing::{service::OpenCode, Code};
use std::sync::{Mutex, PoisonError};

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
    let end: u64 = end.parse().ok()?;
    let now = unix_time();
    // No command shows one for longer, so the clock was set back.
    if end <= now || end > now + CODE_LASTS {
        return None;
    }
    code.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jetkvm_desktop_pairing::{
        service::{Connection, Message},
        viewer::Introduction,
        KeyPair, Name, Read,
    };
    use std::{fs, sync::Arc};

    #[test]
    fn a_code_is_valid_until_its_end_and_never_for_longer_than_a_command_says() {
        let valid = |file: &str| valid_code(file).map(|code| code.as_str().to_owned());
        let shown = Some("00427183".to_owned());
        assert_eq!(valid(&format!("00427183 {}\n", unix_time() + 100)), shown);
        for wrong in [
            format!("00427183 {}\n", unix_time() - 1),
            format!("00427183 {}\n", unix_time() + 200),
            format!("0042718 {}\n", unix_time() + 100),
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
    /// Counts a try, and returns whether there was one left. None without a code.
    fn try_code(codes: &Codes, store: &Store) -> Option<bool> {
        let name = Name::new("office").unwrap();
        let connection =
            Connection::new(Arc::new(KeyPair::generate()), name.clone(), "1.0.0", None);
        let own = "1.0.0".parse().unwrap();
        let introduction = Introduction::read(connection.message(), &own).unwrap();
        let pairing = introduction.unwrap();
        let pairing = pairing.pair(&KeyPair::generate(), &name, &Code::random());
        let Read::Next(Message::Pair(request)) = connection.read(pairing.message()).unwrap() else {
            panic!("no request");
        };
        codes.use_valid(store, |code| code.answer(request).is_ok())
    }

    #[test]
    fn a_file_that_is_gone_for_a_moment_brings_no_tries_back() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        let codes = Codes::default();
        store.publish(&Code::random()).unwrap();
        let tries = [(); 4].map(|()| try_code(&codes, &store));
        assert_eq!(tries, [Some(true), Some(true), Some(true), Some(false)]);
        let file = folder.path().join("code");
        let content = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(try_code(&codes, &store), None);
        fs::write(&file, content).unwrap();
        assert_eq!(try_code(&codes, &store), Some(false));
        store.publish(&Code::random()).unwrap();
        assert_eq!(try_code(&codes, &store), Some(true));
    }
}
