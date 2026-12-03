//! What the keychain tool prints of an item, read back into bytes: the password line
//! `find-generic-password -g` writes to its standard error, and the attributes `dump-keychain`
//! lists. The tool prints every value one way: a value with a byte outside 0x20 to 0x7E, or a `\`,
//! as `0x` and its bytes in uppercase hex, then a copy for the eye after a space; any other value
//! between double quotes, as it is. `<NULL>` is an attribute that holds nothing.

use secrecy::zeroize::Zeroizing;

// What leads the password line on the tool's standard error.
const PASSWORD_LEAD: &[u8] = b"password: ";

/// One generic password a dump lists, by its service and account.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ListedItem {
    /// The service the item is filed under.
    pub(crate) service: String,
    /// The account the item is filed under.
    pub(crate) account: String,
}

// One item's lines in a dump, as far as they are read.
#[derive(Default)]
struct PrintedItem {
    is_generic_password: bool,
    service: Option<Zeroizing<Vec<u8>>>,
    account: Option<Zeroizing<Vec<u8>>>,
}

/// The item's bytes from the password line on `errors`, the tool's standard error, the last such
/// line where several are; `None` where no line reads as a printed value.
pub(crate) fn password_from_errors(errors: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let line = errors
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(PASSWORD_LEAD))
        .next_back()?;
    printed_value(line)
}

/// Every generic password `dump` lists, the tool's `dump-keychain` output, whose service and
/// account are text.
pub(crate) fn listed_items(dump: &[u8]) -> Vec<ListedItem> {
    let mut items = Vec::new();
    let mut item = PrintedItem::default();
    for line in dump.split(|byte| *byte == b'\n') {
        if line.starts_with(b"keychain: ") {
            items.extend(item.listed());
            item = PrintedItem::default();
        } else if let Some(class) = line.strip_prefix(b"class: ") {
            item.is_generic_password = class == b"\"genp\"";
        } else if let Some(value) = attribute(line, b"\"svce\"<blob>=") {
            item.service = printed_value(value);
        } else if let Some(value) = attribute(line, b"\"acct\"<blob>=") {
            item.account = printed_value(value);
        }
    }
    items.extend(item.listed());
    items
}

impl PrintedItem {
    // The item as listed, `None` unless it is a generic password whose service and account are
    // text.
    fn listed(self) -> Option<ListedItem> {
        if !self.is_generic_password {
            return None;
        }
        let text = |name: Option<Zeroizing<Vec<u8>>>| {
            name.and_then(|name| String::from_utf8(name.to_vec()).ok())
        };
        Some(ListedItem {
            service: text(self.service)?,
            account: text(self.account)?,
        })
    }
}

// The value of the attribute `lead` names on `line`, which the dump indents.
fn attribute<'line>(line: &'line [u8], lead: &[u8]) -> Option<&'line [u8]> {
    line.trim_ascii_start().strip_prefix(lead)
}

// The bytes `printed` stands for: hex after `0x` up to the first space, else the text between the
// two double quotes; `None` for `<NULL>` and for anything else.
fn printed_value(printed: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if let Some(hex) = printed.strip_prefix(b"0x") {
        let hex = hex.split(|byte| *byte == b' ').next().unwrap_or_default();
        let mut bytes = Zeroizing::new(vec![0; hex.len() / 2]);
        let decoded = base16ct::upper::decode(hex, &mut bytes).ok()?.len();
        bytes.truncate(decoded);
        return Some(bytes);
    }
    if printed.is_empty() {
        return Some(Zeroizing::new(Vec::new()));
    }
    let text = printed.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    Some(Zeroizing::new(text.to_vec()))
}
