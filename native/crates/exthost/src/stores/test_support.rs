//! Fake stores for the tests of store installs, here and in the workbench: galleries on localhost.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{Origin, Store, StoreKind, Stores, Verify};

/// Open VSX's answer to `/vscode/redhat/vscode-yaml/latest`: a pre-release 2.1.2026112008 and the release 2.0.0.
pub const VSCODE_YAML: &str = include_str!("vscode/vscode-yaml-latest.json");

/// vscode-yaml republished as `id` with these `extensionDependencies` and `extensionPack` in every version.
pub fn gallery_entry(id: &str, dependencies: &[&str], pack: &[&str]) -> Value {
    let mut raw: Value = serde_json::from_str(VSCODE_YAML).unwrap();
    let (publisher, name) = id.split_once('.').unwrap();
    raw["publisher"]["publisherName"] = publisher.into();
    raw["extensionName"] = name.into();
    raw["extensionId"] = format!("uuid-{id}").into();
    for version in raw["versions"].as_array_mut().unwrap() {
        let properties = version["properties"].as_array_mut().unwrap();
        properties.retain(|property| !property["key"].as_str().unwrap().starts_with("Microsoft.VisualStudio.Code.Extension"));
        properties.push(json!({ "key": "Microsoft.VisualStudio.Code.ExtensionDependencies", "value": dependencies.join(",") }));
        properties.push(json!({ "key": "Microsoft.VisualStudio.Code.ExtensionPack", "value": pack.join(",") }));
    }
    raw
}

/// `entry` without its signature and public key, as a gallery that signs nothing serves it.
pub fn unsigned(mut entry: Value) -> Value {
    for version in entry["versions"].as_array_mut().unwrap() {
        version["files"].as_array_mut().unwrap().retain(|file| !file["assetType"].as_str().unwrap().contains("Signature") && file["assetType"] != "Microsoft.VisualStudio.Services.PublicKey");
    }
    entry
}

/// A gallery on localhost that answers each query with the `entries` whose id the query names, by name or by uuid, or
/// whose name is its search text.
pub fn serve_gallery(entries: Vec<(String, Value)>) -> String {
    serve_logged_gallery(entries).0
}

/// `serve_gallery` with the body of every request it answered.
pub fn serve_logged_gallery(entries: Vec<(String, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let query = String::from_utf8_lossy(&body).to_lowercase();
            log.lock().unwrap().push(query.clone());
            let searched = |id: &str| id.split_once('.').is_some_and(|(_, name)| query.contains(&format!("\"{name}\"")));
            let named: Vec<&Value> = entries.iter().filter(|(id, _)| query.contains(id.as_str()) || searched(id)).map(|(_, entry)| entry).collect();
            let body = json!({ "results": [{ "extensions": named, "resultMetadata": [{ "metadataType": "ResultCount", "metadataItems": [{ "name": "TotalCount", "count": named.len() }] }] }] }).to_string();
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            reader.into_inner().write_all(reply.as_bytes()).unwrap();
        }
    });
    (url, requests)
}

/// A URL where nothing answers.
pub fn closed_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// The user's vscode store `id` at `url`, enabled, asking for the gallery's signatures.
pub fn vscode_store(id: &str, url: &str) -> Store {
    Store { id: id.into(), name: id.into(), kind: StoreKind::VsCode, url: url.into(), enabled: true, verify: Verify::Gallery, origin: Origin::User }
}

/// The stores of a window whose product Open VSX moved to `url`: one product store `open-vsx`.
pub fn product_gallery(url: &str, product_version: &str) -> Stores {
    Stores::new(vec![Store { origin: Origin::Product, ..vscode_store("open-vsx", url) }], product_version)
}
