use std::io::{Read, Write};
use std::time::{Duration, Instant};

use exthost::extension_management::{UserExtensions, WindowExtensions};
use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
use exthost::proposed_api::ProposedApi;
use exthost::rpc::{self, Arg, Message, Reply};
use exthost::session::Session;
use exthost::{ExtensionHost, Inbox, proxy_id};
use serde_json::json;

use super::WorkbenchMainThread;

/// mainThreadLanguageFeatures.ts `$resolvePasteFileData`: the bytes of the data transfer's file, read on the session
/// thread once the workbench named the file.
#[test]
fn resolve_paste_file_data_answers_the_files_bytes() {
    let file = std::env::temp_dir().join(format!("resolve-paste-file-data-{}", std::process::id()));
    std::fs::write(&file, b"pasted bytes").unwrap();
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let (forward, mut forwarded) = futures::channel::mpsc::unbounded();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(request.method)), std::sync::mpsc::channel().1);
    let (requests, mut asked) = futures::channel::mpsc::unbounded();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.148.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    session.main_thread = Some(Box::new(WorkbenchMainThread { requests, messages: std::sync::mpsc::channel().1, waiting: Vec::new(), content_providers: Default::default(), extensions }));

    let args = vec![Arg::Json(json!(7)), Arg::Json(json!(1)), Arg::Json(json!("file-id"))];
    let request = Message::Request { req: 1, rpc_id: proxy_id("MainThreadLanguageFeatures"), method: "$resolvePasteFileData".into(), args, cancellable: false };
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Regular, id: 1, ack: 0, data: rpc::encode(&request) }, &mut bytes);
    peer.write_all(&bytes).unwrap();
    std::thread::spawn(move || drop(session.pump(Duration::from_secs(5))));

    let deadline = Instant::now() + Duration::from_secs(5);
    let asked = loop {
        if let Ok(request) = asked.try_recv() {
            break request;
        }
        assert!(Instant::now() < deadline, "the session thread never asked the workbench; forwarded: {:?}", forwarded.try_recv());
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(asked.method, "$resolvePasteFileData");
    asked.reply.send(Ok(json!(file.to_str().unwrap()))).unwrap();

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let mut chunk = vec![0; 64 * 1024];
    let reply = loop {
        if let Some(frame) = reader.next_frame().unwrap() {
            match rpc::decode(&frame.data) {
                Ok(Message::ReplyOk { value, .. }) if frame.kind == FrameType::Regular => break Ok(value),
                Ok(Message::ReplyErr { error, .. }) if frame.kind == FrameType::Regular => break Err(error),
                _ => continue,
            }
        }
        let read = peer.read(&mut chunk).expect("the session answers");
        reader.push(&chunk[..read]);
    };
    std::fs::remove_file(&file).unwrap();
    assert_eq!(reply, Ok(Reply::Buffer(b"pasted bytes".to_vec())));
}

/// mainThreadWorkspace.ts `_onDidChangeWorkspace`: a folder change reaches the session's search folders.
#[test]
fn workspace_folders_sent_by_the_workbench_become_the_sessions_search_folders() {
    let root = std::env::temp_dir();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), root.join("User"), None)));
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, _peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.workspace = Some(exthost::main_thread_workspace::MainThreadWorkspace::new(Vec::new(), settings, std::path::Path::new("/app"), waker));
    let (sender, messages) = std::sync::mpsc::channel();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(root.clone(), "1.148.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    let mut main_thread = WorkbenchMainThread { requests: futures::channel::mpsc::unbounded().0, messages, waiting: Vec::new(), content_providers: Default::default(), extensions };

    crate::host_sync::HostSync::new(sender).send_workspace_data(&config::workspace::Workspace::folder(root.clone()));
    exthost::main_thread::MainThread::flush(&mut main_thread, &mut session);
    assert_eq!(session.workspace.as_ref().unwrap().file_folders(), [root]);
}
