use sidekicks_platforms::Spawner;
use sidekicks_store::credential_store::os::{KEYCHAIN_CALL_TIMEOUT, KeychainTurn};

use super::{
    CONFIG_FOLDER_VARIABLE, ClaudeSignInReader, ClaudeSignInReading,
    SECURE_STORAGE_FOLDER_VARIABLE, claude_keychain_account, claude_keychain_service,
};
use crate::captured_logs::CapturedLogs;
use crate::driver::claude::session::scripted::starts::stand_in_keychain;

// A token no log line may hold.
const PLANTED_TOKEN: &str = "planted-access-token-value";

// A credential file planted under a temporary folder is read, left byte for byte as it was,
// and no log line of the read holds its token, through a reading and an unreadable file
// alike. Killed by a write to the file, and by a log line carrying the token.
#[tokio::test]
async fn the_read_leaves_the_file_as_it_was_and_logs_no_token() {
    let folder = tempfile::tempdir().expect("a test folder");
    let credentials = folder.path().join(".credentials.json");
    let planted = format!(
        concat!(
            r#"{{"claudeAiOauth":{{"accessToken":"{PLANTED_TOKEN}","#,
            r#""refreshToken":"{PLANTED_TOKEN}-r","expiresAt":1767225600000,"#,
            r#""scopes":["user:inference","user:mcp_servers"],"subscriptionType":"max"}}}}"#,
        ),
        PLANTED_TOKEN = PLANTED_TOKEN,
    );
    std::fs::write(&credentials, &planted).expect("the file is planted");
    let environment = vec![
        (
            "CLAUDE_CONFIG_DIR".to_owned(),
            folder.path().display().to_string(),
        ),
        (
            SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
            folder.path().display().to_string(),
        ),
        ("USER".to_owned(), "tester".to_owned()),
    ];
    let reader = ClaudeSignInReader::without_keychain();
    let (lines, _default) = CapturedLogs::start();

    let ClaudeSignInReading::Read(sign_in) = reader.read(&environment, None).await else {
        panic!("the file's record");
    };
    assert_eq!(sign_in.access_token.as_str(), PLANTED_TOKEN);
    assert_eq!(sign_in.scopes, ["user:inference", "user:mcp_servers"]);
    assert!(!format!("{sign_in:?}").contains(PLANTED_TOKEN));
    assert_eq!(
        std::fs::read(&credentials).expect("the file is still there"),
        planted.as_bytes()
    );

    // A file whose token sits where a number belongs is unreadable, and its parse error,
    // which quotes the value, reaches no log line.
    let unreadable = format!(r#"{{"claudeAiOauth":{{"expiresAt":"{PLANTED_TOKEN}"}}}}"#);
    std::fs::write(&credentials, &unreadable).expect("the file is planted");
    assert!(matches!(
        reader.read(&environment, None).await,
        ClaudeSignInReading::Absent
    ));
    assert_eq!(
        std::fs::read(&credentials).expect("the file is still there"),
        unreadable.as_bytes()
    );

    let logged = lines.text();
    assert!(!logged.is_empty(), "the unreadable file is logged");
    assert!(
        !logged.contains(PLANTED_TOKEN),
        "a log line holds the token: {logged}"
    );
}

#[test]
fn the_keychain_item_name_uses_the_secure_storage_folder() {
    assert_eq!(
        claude_keychain_service(&[
            (
                CONFIG_FOLDER_VARIABLE.to_owned(),
                "/accounts/work/.claude".to_owned()
            ),
            (
                SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
                "/accounts/work/secure".to_owned()
            ),
        ]),
        "Claude Code-credentials-c8d32363"
    );
}

// With no credential file, the keychain item named for the account's folder is read through
// the keychain tool, by its account and service, and its token reaches no log line. Killed by
// the item read in the daemon's own process, which never reaches the tool, and by a read
// naming another item.
#[tokio::test]
async fn the_keychain_item_is_read_through_the_keychain_tool() {
    let keychain = stand_in_keychain();
    // Only a system whose providers keep their sign-in in a keychain item has the tool.
    let Some(tool) = keychain.sign_in_move() else {
        return;
    };
    let folder = tempfile::tempdir().expect("a test folder");
    let environment = vec![
        (
            SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
            folder.path().display().to_string(),
        ),
        ("USER".to_owned(), "tester".to_owned()),
    ];
    let service = claude_keychain_service(&environment);
    let account = claude_keychain_account(&environment);
    let record = format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{PLANTED_TOKEN}","scopes":["user:inference"]}}}}"#
    );
    keychain.put_item(&service, &account, record.as_bytes());
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let turn = KeychainTurn::new(KEYCHAIN_CALL_TIMEOUT);
    let reader = ClaudeSignInReader::new(Some(tool), &spawner, &turn);
    let (lines, _default) = CapturedLogs::start();

    let ClaudeSignInReading::Read(sign_in) = reader.read(&environment, None).await else {
        panic!("the keychain item's record");
    };

    assert_eq!(sign_in.access_token.as_str(), PLANTED_TOKEN);
    assert_eq!(sign_in.scopes, ["user:inference"]);
    assert_eq!(
        keychain.calls(),
        [[
            "find-generic-password",
            "-a",
            account.as_str(),
            "-s",
            service.as_str(),
            "-g"
        ]]
    );
    let logged = lines.text();
    assert!(
        !logged.contains(PLANTED_TOKEN),
        "a log line holds the token: {logged}"
    );
}
