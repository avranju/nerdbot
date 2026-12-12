//! Security boundaries exercised with local fixtures only.
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ContentPart};
use nerdbot::{
    agent::run_mode::AgentRunMode,
    channel::{ConversationAddress, SenderIdentity},
    config::AppConfig,
    error::AgentError,
    llm::{LlmClient, LlmExecutor},
    scheduler::models::{JobStatus, ScheduleType},
    storage::{Database, jobs},
    telegram::TelegramBot,
    tools::{
        files::*,
        messaging::SendUserMessage,
        shell::{ShellConfig, ShellExecute},
        traits::{Tool, ToolContext},
    },
    zulip::{ZulipBot, attachment::process_inbound_attachments},
};
use serde_json::json;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::Duration,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn context(root: &Path) -> ToolContext {
    ToolContext {
        run_mode: AgentRunMode::InteractiveReply {
            address: ConversationAddress::telegram_chat(7),
            sender: SenderIdentity::new("1", None),
        },
        workspace_root: root.into(),
        access_policy: Default::default(),
        pool: None,
        channel_registry: None,
        scheduler_notifier: None,
    }
}

#[test]
fn shell_requires_explicit_trust_and_transport_requires_https() {
    let mut config = AppConfig::default();
    assert!(!config.shell.enabled);
    config.shell.enabled = true;
    config.shell.sandbox_mode = "none".into();
    assert!(config.validate().is_err());
    config.channels.telegram.allowed_senders.push("1".into());
    config.validate().unwrap();
    config.channels.zulip.enabled = true;
    config.channels.zulip.site_url = "https://zulip.example".into();
    assert!(config.validate().is_err());
    config
        .channels
        .zulip
        .allowed_senders
        .push("user@example.com".into());
    config.validate().unwrap();
    config.channels.zulip.site_url = "http://zulip.example".into();
    assert!(config.validate().is_err());
    config.channels.zulip.site_url = "http://[::1]:8000".into();
    config.validate().unwrap();
    config.llm.endpoint = Some("http://remote.example".into());
    assert!(config.validate().is_err());
    assert!(LlmClient::from_config(&config).is_err());
    config.llm.endpoint = None;
    config.shell.sandbox_mode = "unavailable".into();
    assert!(config.validate().is_err());
}

#[tokio::test]
async fn unrestricted_source_cannot_cross_channels() {
    for (source, target) in [("telegram", "zulip"), ("zulip", "telegram")] {
        let mut ctx = context(Path::new("."));
        ctx.run_mode = AgentRunMode::InteractiveReply {
            address: ConversationAddress::new(source, "1", None),
            sender: SenderIdentity::new("sender", None),
        };
        assert!(matches!(SendUserMessage.execute(json!({"text":"hello","conversation":{"channel_id":target,"conversation_id":"1","thread_id":"topic"}}),ctx).await,Err(AgentError::PermissionDenied)));
    }
}

#[tokio::test]
async fn files_use_pinned_directories_and_enforce_handle_limits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let ctx = context(&root);
    let cfg = FileConfig {
        max_read_bytes: 4,
        max_write_bytes: 4,
    };
    let write = WriteFile::new(cfg.clone());
    let read = ReadFile::new(cfg.clone());
    let append = AppendFile::new(cfg.clone());
    for path in [root.join("../new"), root.join("link/new")] {
        let _ = symlink(temp.path(), root.join("link"));
        for tool in [&write as &dyn Tool, &append] {
            assert!(
                tool.execute(json!({"path":path,"content":"x"}), ctx.clone())
                    .await
                    .is_err()
            );
        }
    }
    assert!(!temp.path().join("new").exists());
    write
        .execute(json!({"path":"sub/file","content":"abcd"}), ctx.clone())
        .await
        .unwrap();
    assert!(
        read.execute(json!({"path":"sub/file"}), ctx.clone())
            .await
            .is_ok()
    );
    assert!(
        append
            .execute(json!({"path":"sub/file","content":"!"}), ctx.clone())
            .await
            .is_err()
    );
    std::fs::write(root.join("sub/file"), "abcde").unwrap();
    assert!(
        read.execute(json!({"path":"sub/file"}), ctx.clone())
            .await
            .is_err()
    );
    assert!(
        ListDirectory::new(cfg)
            .execute(json!({}), ctx.clone())
            .await
            .is_err()
    );
    rustix::fs::mknodat(
        rustix::fs::CWD,
        root.join("pipe"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR,
        0,
    )
    .unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            read.execute(json!({"path":"pipe"}), ctx)
        )
        .await
        .unwrap()
        .is_err()
    );
}

#[tokio::test]
async fn path_swaps_never_overwrite_a_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let outside = tmp.path().join("sibling");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("marker"), "private").unwrap();
    let ctx = context(&root);
    let path = root.join("sub");
    let swaps = std::thread::spawn(move || {
        for _ in 0..500 {
            if std::fs::rename(&path, root.join("pinned")).is_err() {
                continue;
            }
            if symlink(&outside, &path).is_ok() {
                std::fs::remove_file(&path).unwrap();
            }
            let _ = std::fs::rename(root.join("pinned"), &path);
        }
    });
    for _ in 0..150 {
        let _ = WriteFile::default_for_test()
            .execute(json!({"path":"sub/marker","content":"ok"}), ctx.clone())
            .await;
    }
    swaps.join().unwrap();
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("sibling/marker")).unwrap(),
        "private"
    );
}

#[tokio::test]
async fn shell_ceilings_and_process_group_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let tool = ShellExecute::new(ShellConfig {
        timeout_secs: 1,
        max_output_bytes: 8,
        ..Default::default()
    });
    let out = tool
        .execute(
            json!({"command":"printf 12345678; printf abcdefgh >&2","max_output_bytes":99999}),
            context(tmp.path()),
        )
        .await
        .unwrap();
    assert_eq!(out.data["truncated"], true);
    let out = tool
        .execute(
            json!({"command":"(sleep 1.3; echo late > late) & wait","timeout_seconds":10}),
            context(tmp.path()),
        )
        .await
        .unwrap();
    assert!(!out.success);
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert!(!tmp.path().join("late").exists());
}

#[tokio::test]
#[ignore = "requires Bubblewrap and permission to create user namespaces"]
async fn both_bwrap_modes_hide_home_files_and_allow_workspace_writes() {
    let home = tempfile::tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    std::fs::write(home.path().join("private"), "private").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    for mode in ["bwrap", "bwrap-strict"] {
        let tool = ShellExecute::new(ShellConfig {
            sandbox_mode: mode.into(),
            ..Default::default()
        });
        let command = format!(
            "test ! -e '{}/private' && echo hello > visible && cat visible",
            home.path().display()
        );
        let output = tool
            .execute(json!({"command":command}), context(workspace.path()))
            .await
            .unwrap();
        assert!(output.success, "{output:?}");
        assert_eq!(output.data["output"], "hello\n");
    }
}

#[tokio::test]
async fn sqlite_modes_and_job_deletion_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("data/bot.db");
    let db = Database::new(file.clone()).await.unwrap();
    db.init().await.unwrap();
    assert_eq!(
        std::fs::metadata(file.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let now = chrono::Utc::now();
    let job = jobs::create_job(
        db.pool(),
        ConversationAddress::telegram_chat(1),
        "job".into(),
        "hello".into(),
        ScheduleType::Cron,
        Some(now),
    )
    .await
    .unwrap();
    jobs::update_job_run_state(db.pool(), &job.id, JobStatus::Running, now, Some(now), true)
        .await
        .unwrap();
    assert!(
        jobs::next_excluding(db.pool(), std::slice::from_ref(&job.id))
            .await
            .unwrap()
            .is_none()
    );
    jobs::disable_job(db.pool(), &job.id).await.unwrap();
    jobs::finish_run(db.pool(), &job.id, JobStatus::Success, now)
        .await
        .unwrap();
    db.pool().close().await;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let db = Database::new(file.clone()).await.unwrap();
    assert_eq!(
        std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !jobs::get_job(db.pool(), &job.id)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
}

fn model(server: &MockServer, timeout_secs: u64) -> LlmClient {
    let mut config = AppConfig::default();
    config.llm.endpoint = Some(server.uri());
    config.llm.max_retries = 0;
    config.llm.timeout_secs = timeout_secs;
    LlmClient::from_config(&config).unwrap()
}
async fn request(client: &LlmClient) -> AgentError {
    client
        .complete(
            "test",
            ChatRequest::new(vec![ChatMessage::user("private-request")]),
            ChatOptions::default(),
        )
        .await
        .unwrap_err()
}

#[tokio::test]
async fn llm_errors_omit_private_content_and_redirects_are_not_followed() {
    let target = MockServer::start().await;
    for status in [200, 403, 307] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("location", target.uri())
                    .set_body_string("malformed private-response"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = request(&model(&server, 5)).await;
        assert!(!format!("{error:?}").contains("private-"));
    }
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn stalled_provider_obeys_deadline_and_shutdown() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    assert!(matches!(
        request(&model(&server, 1)).await,
        AgentError::Timeout(_)
    ));
    let client = model(&server, 20);
    let pending = tokio::spawn({
        let client = client.clone();
        async move { request(&client).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.shutdown();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap()
            .to_string()
            .contains("stopping")
    );
}

#[tokio::test]
async fn telegram_errors_do_not_expose_token_or_arbitrary_body() {
    let server = MockServer::start().await;
    let token = "123:private-token";
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string(token))
        .mount(&server)
        .await;
    let bot = TelegramBot::new_with_base_url(token.into(), format!("{}/bot{token}", server.uri()));
    assert!(
        !bot.get_file("1")
            .await
            .unwrap_err()
            .to_string()
            .contains(token)
    );
    drop(server);
    assert!(
        !bot.get_file("1")
            .await
            .unwrap_err()
            .to_string()
            .contains(token)
    );
}

#[tokio::test]
async fn zulip_checks_paths_before_auth_and_coalesces_duplicate_uploads() {
    let server = MockServer::start().await;
    let bot = ZulipBot::new(server.uri(), "bot@example.org".into(), "fixture".into());
    for path in [
        "/other",
        "/user_uploads/../other",
        "/user_uploads/%2e%2e/other",
        "/user_uploads/a%2fb",
        "/user_uploads/%252e%252e/other",
    ] {
        assert!(bot.download_file(path, 1024).await.is_err());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("data"))
        .expect(2)
        .mount(&server)
        .await;
    let (_,parts,_)=process_inbound_attachments("[a.txt](/user_uploads/1/a.txt) [a.txt](/user_uploads/1/a.txt) [b.txt](/user_uploads/1/b.txt) [c.txt](/user_uploads/1/c.txt)",&bot,8,100).await.unwrap();
    assert_eq!(parts.len(), 2);
}

#[tokio::test]
async fn both_channels_convert_small_heic_and_enforce_output_limits() {
    let data = include_bytes!("fixtures/blue.heic");
    assert!(
        nerdbot::attachments::convert_bounded(data.to_vec(), None, 64)
            .await
            .is_err()
    );
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/getFile")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{"file_id":"1","file_unique_id":"1","file_path":"test.heic"}}))).mount(&server).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data))
        .mount(&server)
        .await;
    let telegram = TelegramBot::new_with_base_url("fixture".into(), server.uri());
    let file = telegram
        .process_attachment(
            "1",
            Some("test.heic"),
            Some("image/heic"),
            data.len() as u64,
            8192,
            100,
        )
        .await
        .unwrap();
    let zulip = ZulipBot::new(server.uri(), "bot@example.org".into(), "fixture".into());
    let (_, parts, _) =
        process_inbound_attachments("[test.heic](/user_uploads/1/test.heic)", &zulip, 8192, 100)
            .await
            .unwrap();
    for part in [&file.content_part, &parts[0]] {
        assert!(
            matches!(part,ContentPart::Binary(b) if b.content_type=="image/jpeg"),
            "{part:?}"
        );
    }
}
