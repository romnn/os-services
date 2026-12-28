//! The commands that show and change who may connect. Each returns what it has
//! to say to the user.

use super::{Known, Store};
use jetkvm_desktop_pairing::Code;

/// Shows a code that pairs one viewer with the service that runs here.
pub fn pair() -> Result<String, String> {
    let store = Store::of_user()?;
    if !store.service_runs() {
        return Err("the service for viewers does not run here, so start it first".into());
    }
    show_code(&store)
}

fn show_code(store: &Store) -> Result<String, String> {
    let code = Code::random();
    store.publish(&code)?;
    let (first, second) = code.as_str().split_at(4);
    Ok(format!(
        "The code is {first} {second}\n\
         Connect to this computer with jetkvm-desktop, and type the code there within two \
         minutes. It lets in one viewer."
    ))
}

/// What to say at the end of the setup: how the first viewer gets in. A code is
/// soon over, so there is one only for a service that `runs`. `pair` is the
/// command that shows one later.
pub fn after_setup(runs: bool, pair: &str) -> Result<String, String> {
    let store = Store::of_user()?;
    let known = store.known();
    if known.unreadable().is_some() || !known.guests.is_empty() {
        return Ok(format!("To let in another viewer:\n  {pair}"));
    }
    if !runs {
        return Ok(format!("To let in a viewer once it runs:\n  {pair}"));
    }
    Ok(format!(
        "{}\nFor another code:\n  {pair}",
        show_code(&store)?
    ))
}

pub fn print_key() -> Result<String, String> {
    Ok(Store::of_user()?.key()?.public().to_string())
}

pub fn list_viewers() -> Result<String, String> {
    Ok(list(&Store::of_user()?.known()))
}

fn list(known: &Known) -> String {
    let viewers = known.guests.iter().map(|viewer| {
        let from = match (viewer.declared, viewer.paired) {
            (Some(_), true) => "from the settings and by a code",
            (Some(_), false) => "from the settings",
            (None, _) => "by a code",
        };
        format!("{}\t{}\t{from}", viewer.name, viewer.key)
    });
    let mut lines: Vec<String> = viewers.collect();
    if lines.is_empty() {
        lines.push("No viewer may connect yet.".into());
    }
    lines.extend(known.unreadable().map(|unreadable| {
        format!("Nobody from this file may connect until it is mended: {unreadable}")
    }));
    lines.join("\n")
}

/// Forgets a viewer that a code paired. One that the user declared goes only from
/// the settings, which no program writes.
pub fn forget_viewer(name: &str) -> Result<String, String> {
    forget(&Store::of_user()?, name)
}

fn forget(store: &Store, name: &str) -> Result<String, String> {
    let known = store.known();
    // What the list does not show, because a file cannot be read.
    let unsure = known.unreadable().map_or(String::new(), |unreadable| {
        format!("\nThis file may have more to say, but cannot be read: {unreadable}")
    });
    let guest = known.called(name);
    let guest = guest.ok_or_else(|| format!("no viewer is called {name}{unsure}"))?;
    if guest.paired {
        store.remove(&guest.key)?;
    }
    if let Some(line) = guest.declared {
        let settings = store.settings.display();
        return Err(format!(
            "{name} may connect until you remove line {line} of {settings}"
        ));
    }
    Ok(format!("{name} may no longer connect.{unsure}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jetkvm_desktop_pairing::{KeyPair, Name, PublicKey};
    use std::fs;

    fn new_key() -> PublicKey {
        KeyPair::generate().public()
    }

    fn name(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    #[test]
    fn a_paired_viewer_goes_with_a_command_and_a_declared_one_with_its_line() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        assert!(list(&store.known()).starts_with("No viewer may connect"));
        let [tablet, laptop, both] = [0; 3].map(|_| new_key());
        store.add(tablet, &name("tablet")).unwrap();
        store.add(both, &name("phone")).unwrap();
        fs::write(
            &store.settings,
            format!("[viewers]\nlaptop = \"{laptop}\"\nmobile = \"{both}\"\n"),
        )
        .unwrap();
        assert_eq!(
            list(&store.known()),
            format!(
                "laptop\t{laptop}\tfrom the settings\n\
                 mobile\t{both}\tfrom the settings and by a code\n\
                 tablet\t{tablet}\tby a code"
            )
        );

        assert!(forget(&store, "tablet").is_ok());
        assert_eq!(
            forget(&store, "tablet").unwrap_err(),
            "no viewer is called tablet"
        );
        // The other two may still connect, now only because of the settings.
        for (called, line) in [("laptop", "line 2 of"), ("mobile", "line 3 of")] {
            let error = forget(&store, called).unwrap_err();
            assert!(error.contains(line), "{error}");
        }
        assert_eq!(
            list(&store.known()),
            format!("laptop\t{laptop}\tfrom the settings\nmobile\t{both}\tfrom the settings")
        );
    }

    /// The name in `paired.toml` is one that nobody sees, once another viewer has it
    /// in the settings.
    #[test]
    fn the_viewer_that_goes_is_the_one_that_the_list_shows() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        let [mobile, phone] = [new_key(), new_key()];
        store.add(mobile, &name("phone")).unwrap();
        let settings = format!("[viewers]\nphone = \"{phone}\"\n");
        fs::write(&store.settings, &settings).unwrap();
        assert!(forget(&store, "phone").is_err());
        assert_eq!(store.known().guest(&mobile).unwrap().name, name("phone 2"));
        forget(&store, "phone 2").unwrap();
        assert!(store.known().guest(&mobile).is_none());

        store.add(mobile, &name("phone")).unwrap();
        fs::write(
            &store.settings,
            settings + &format!("mobile = \"{mobile}\"\n"),
        )
        .unwrap();
        assert!(forget(&store, "phone").is_err());
        assert!(list(&store.known()).contains("from the settings and by a code"));
    }

    #[test]
    fn a_mistake_in_the_settings_is_shown_with_the_others() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        store.add(new_key(), &name("tablet")).unwrap();
        fs::write(&store.settings, "[viewers]\nlaptop =\n").unwrap();
        let listed = list(&store.known());
        assert!(listed.starts_with("tablet\t"), "{listed}");
        assert!(listed.contains("config.toml: line 2: "), "{listed}");
        let forgotten = forget(&store, "tablet").unwrap();
        assert!(forgotten.contains("config.toml: line 2: "), "{forgotten}");
    }
}
