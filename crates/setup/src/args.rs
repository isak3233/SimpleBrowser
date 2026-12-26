//! Command line switches.

use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub update: bool,
    pub relaunch: bool,
    pub silent: bool,
    pub uninstall: bool,
    pub dir: Option<PathBuf>,
    pub no_register: bool,
    pub delete_data: bool,
}

/// Parses the arguments after the program name. Unknown switches are errors: a typo such as
/// `/noregistr` must never turn a test run into a real installation.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options, String> {
    let mut o = Options::default();
    for arg in args {
        let Some(text) = arg.to_str() else {
            return Err("Ogiltiga tecken i ett argument.".into());
        };
        if text.eq_ignore_ascii_case("/S") {
            o.silent = true;
        } else if text.eq_ignore_ascii_case("/update") {
            o.update = true;
            o.silent = true;
        } else if text.eq_ignore_ascii_case("/relaunch") {
            o.relaunch = true;
        } else if text.eq_ignore_ascii_case("/uninstall") {
            o.uninstall = true;
        } else if text.eq_ignore_ascii_case("/noregister") {
            o.no_register = true;
        } else if text.eq_ignore_ascii_case("/deletedata") {
            o.delete_data = true;
        } else if let Some(dir) = text.get(..3).filter(|p| p.eq_ignore_ascii_case("/D=")) {
            let dir = &text[dir.len()..];
            if dir.is_empty() || o.dir.is_some() {
                return Err("/D= kräver en (1) mapp.".into());
            }
            o.dir = Some(PathBuf::from(dir));
        } else {
            return Err(format!("Okänt argument: {text}"));
        }
    }
    // Deleting data without a question is only for scripts that say so twice.
    if o.delete_data && !(o.uninstall && o.silent) {
        return Err("/deletedata kan bara användas tillsammans med /uninstall /S.".into());
    }
    if o.relaunch && !o.update
        || o.update
            && (o.uninstall || o.delete_data || !o.dir.as_ref().is_some_and(|p| p.is_absolute()))
    {
        return Err("/update kräver en absolut /D= och kan inte användas för avinstallation. /relaunch kräver /update.".into());
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Options, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_switches_in_any_case() {
        let o = run(&["/s", "/UNINSTALL", "/d=C:\\a b\\x", "/NoRegister"]).unwrap();
        assert!(o.silent && o.uninstall && o.no_register && !o.delete_data);
        assert_eq!(o.dir, Some(PathBuf::from("C:\\a b\\x")));
        assert_eq!(run(&[]).unwrap(), Options::default());
    }

    #[test]
    fn rejects_typos_and_bad_combinations() {
        assert!(run(&["/update"]).is_err());
        assert!(run(&["/relaunch"]).is_err());
        assert!(run(&["/update", "/D=relative"]).is_err());
        assert!(run(&["/update", "/uninstall", r"/D=C:\test"]).is_err());
        let update = run(&["/update", "/relaunch", r"/D=C:\test"]).unwrap();
        assert!(update.update && update.relaunch && update.silent);
        let quiet = run(&["/UPDATE", r"/d=C:\a b", "/noregister"]).unwrap();
        assert!(quiet.update && quiet.no_register && !quiet.relaunch);
        assert!(run(&["/update", "/S", r"/D=C:\test", "/deletedata"]).is_err());
        assert!(run(&["/relaunch", r"/D=C:\test"]).is_err());
        assert!(run(&["/update=1", r"/D=C:\test"]).is_err());
        assert!(run(&["/noregistr"]).is_err());
        assert!(run(&["/D="]).is_err());
        assert!(run(&["/D=C:\\a", "/D=C:\\b"]).is_err());
        assert!(run(&["/deletedata"]).is_err());
        assert!(run(&["/uninstall", "/deletedata"]).is_err());
        assert!(run(&["/S", "/deletedata"]).is_err());
        assert!(
            run(&["/uninstall", "/S", "/deletedata"])
                .unwrap()
                .delete_data
        );
    }
}
