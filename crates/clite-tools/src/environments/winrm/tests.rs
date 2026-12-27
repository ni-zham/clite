//! The WinRM client against the mock host: NTLM over plain HTTP with every message sealed.

use std::time::Duration;

use clite_core::CancellationToken;

use super::mock;
use super::*;

fn client(port: u16, password: &str) -> WinRmClient {
    let settings = WinRmSettings {
        name: "winbox".into(),
        address: "127.0.0.1".into(),
        port,
        https: false,
        auth: Auth::Ntlm,
        login: mock::USER.into(),
        ca_cert: String::new(),
        cert_sha256: String::new(),
        channel_binding: true,
    };
    WinRmClient::new(settings, Secret::new(password.into())).unwrap()
}

fn run(client: &std::sync::Arc<WinRmClient>, stdin: &[u8]) -> Result<Output, RunError> {
    let (client, stdin) = (client.clone(), stdin.to_vec());
    block_on_runtime(async move {
        client
            .run(
                "powershell.exe",
                &["-NoProfile".to_string()],
                Some(stdin),
                Duration::from_secs(10),
                1 << 20,
                &CancellationToken::new(),
            )
            .await
    })
    .unwrap()
}

#[test]
fn a_command_runs_over_sealed_http_and_the_shell_is_reused() {
    let mock = mock::start();
    let client = std::sync::Arc::new(client(mock.port, mock::PASSWORD));
    let script = crate::environments::windows::command_script(
        "Get-Date",
        ".",
        crate::environments::windows::Shell::PowerShell,
    );
    let payload = crate::environments::windows::stdin_payload(&script, None);
    let out = run(&client, &payload).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran: Get-Date\r\n");
    assert_eq!(out.exit_code, 0);
    let out = run(&client, &payload).unwrap();
    assert_eq!(out.exit_code, 0);
    let host = mock.host.lock().unwrap();
    assert!(host.logins >= 1, "a handshake on each connection");
    assert_eq!(host.actions.iter().filter(|a| *a == "Create").count(), 1, "one shell for both commands");
    assert_eq!(host.commands, vec!["Get-Date", "Get-Date"]);
    // Nothing crossed the wire in clear: neither the command nor the password.
    for body in &host.wire {
        let text = String::from_utf8_lossy(body);
        assert!(!text.contains("Envelope"), "an unsealed SOAP message went over plain http");
        assert!(!text.contains(mock::PASSWORD));
    }
}

#[test]
fn a_wrong_password_is_refused_without_retrying_forever() {
    let mock = mock::start();
    let client = std::sync::Arc::new(client(mock.port, "zz-bad-pw"));
    let err = run(&client, b"x\n").unwrap_err();
    let RunError::Failed(message) = err else { panic!("{err:?}") };
    assert!(message.contains("refused the credentials"), "{message}");
    assert!(!message.contains("zz-bad-pw"), "the password must not appear: {message}");
    assert_eq!(mock.host.lock().unwrap().logins, 0);
}

#[test]
fn a_failing_command_reports_its_exit_code_and_clixml_stderr() {
    let mock = mock::start();
    let client = std::sync::Arc::new(client(mock.port, mock::PASSWORD));
    let script = crate::environments::windows::command_script(
        "fail",
        ".",
        crate::environments::windows::Shell::PowerShell,
    );
    let out = run(&client, &crate::environments::windows::stdin_payload(&script, None)).unwrap();
    assert_eq!(out.exit_code, 3);
    assert_eq!(soap::clean_clixml(&String::from_utf8_lossy(&out.stderr)).trim(), "it failed");
}

#[test]
fn an_unreachable_host_is_an_error_not_a_hang() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = std::sync::Arc::new(client(port, mock::PASSWORD));
    let err = run(&client, b"x\n").unwrap_err();
    let RunError::Failed(message) = err else { panic!("{err:?}") };
    assert!(message.contains("could not reach winbox"), "{message}");
}

#[test]
fn basic_over_plain_http_is_refused() {
    let settings = WinRmSettings {
        name: "winbox".into(),
        address: "10.0.0.5".into(),
        port: 5985,
        https: false,
        auth: Auth::Basic,
        login: "admin".into(),
        ca_cert: String::new(),
        cert_sha256: String::new(),
        channel_binding: true,
    };
    let err = WinRmClient::new(settings, Secret::new("pw".into())).unwrap_err();
    assert!(err.contains("unencrypted"), "{err}");
}

#[test]
fn endpoints_and_sealing() {
    let mut settings = WinRmSettings {
        name: "w".into(),
        address: "fe80::1".into(),
        port: 5986,
        https: true,
        auth: Auth::Ntlm,
        login: "u".into(),
        ca_cert: String::new(),
        cert_sha256: String::new(),
        channel_binding: true,
    };
    assert_eq!(settings.endpoint(), "https://[fe80::1]:5986/wsman");
    settings.address = "win-build".into();
    settings.https = false;
    settings.port = 5985;
    assert_eq!(settings.endpoint(), "http://win-build:5985/wsman");

    // A sealed message comes back whole through a mirrored session, and a tampered one does not.
    let key = [7u8; 16];
    let mut client = ntlm::NtlmSession::new(&key, true, true);
    let mut server = ntlm::NtlmSession::new(&key, true, false);
    let body = seal(&mut client, b"<s:Envelope/>");
    assert!(String::from_utf8_lossy(&body).contains("Length=13"));
    assert_eq!(unseal(&mut server, &body).unwrap(), b"<s:Envelope/>");
    let mut tampered = seal(&mut client, b"<s:Envelope/>");
    let at = tampered.len() - 30;
    tampered[at] ^= 1;
    assert!(unseal(&mut server, &tampered).is_err());
    assert!(unseal(&mut server, b"garbage").is_err());
}

#[test]
fn the_challenge_header_is_found() {
    let headers = ["Basic realm=\"WSMAN\"", "Negotiate TlRMTVNTUAAC"];
    assert_eq!(challenge_from(headers.into_iter()).unwrap(), BASE64.decode("TlRMTVNTUAAC").unwrap());
    assert!(challenge_from(std::iter::empty()).is_none());
    assert!(shell_gone(
        "The request for the Windows Remote Shell with ShellId X failed because the shell was not found on the server."
    ));
    assert!(!shell_gone("Access is denied."));
}

#[test]
fn https_with_a_pinned_certificate_binds_ntlm_to_the_channel() {
    use sha2::Digest;
    let (mock, der) = mock::start_tls();
    let pin: String = sha2::Sha256::digest(&der).iter().map(|b| format!("{b:02x}")).collect();
    let make = |sha256: &str| {
        let settings = WinRmSettings {
            name: "winbox".into(),
            address: "127.0.0.1".into(),
            port: mock.port,
            https: true,
            auth: Auth::Ntlm,
            login: mock::USER.into(),
            ca_cert: String::new(),
            cert_sha256: sha256.to_string(),
            channel_binding: true,
        };
        std::sync::Arc::new(WinRmClient::new(settings, Secret::new(mock::PASSWORD.into())).unwrap())
    };
    let script = crate::environments::windows::command_script(
        "hostname",
        ".",
        crate::environments::windows::Shell::PowerShell,
    );
    let payload = crate::environments::windows::stdin_payload(&script, None);
    let out = run(&make(&pin), &payload).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran: hostname\r\n");
    let host = mock.host.lock().unwrap();
    assert!(host.logins >= 1 && host.bound_logins == host.logins, "NTLM is bound to the TLS channel");
    drop(host);

    // Another certificate's pin is refused before anything is sent.
    let before = mock.host.lock().unwrap().wire.len();
    let err = run(&make(&"ab".repeat(32)), &payload).unwrap_err();
    let RunError::Failed(message) = err else { panic!("{err:?}") };
    assert!(message.contains("not the pinned one"), "{message}");
    assert_eq!(mock.host.lock().unwrap().wire.len(), before);
}
