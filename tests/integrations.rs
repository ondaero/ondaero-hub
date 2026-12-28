// SPDX-License-Identifier: GPL-3.0-or-later
//! A cloud hub's outside integrations: signing MCP clients in with OAuth, what each may see and change, and several of
//! them at work on one board.

mod common;
#[path = "common/providers.rs"]
mod providers;

use base64::Engine;
use common::{Client, Reply, TestHub};
use serde_json::{Value, json};

const BACK: &str = "http://127.0.0.1:5555/cb";
const MCP_URL: &str = "https://mcp.example.test/mcp";
const VERIFIER: &str = "a-long-enough-verifier-of-forty-three-chars-or-more-0123456789";

async fn cloud() -> TestHub {
    let mut cloud = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    cloud.mcp_url = MCP_URL.into();
    TestHub::start_cloud_with(cloud).await
}

/// A person with the token of a device of theirs.
async fn person(hub: &TestHub, email: &str) -> (String, String) {
    let person = common::account(hub, email).await;
    let device = common::device_for(hub, &person, "PC", "windows", "owner").await.0;
    (person, device)
}

async fn rest(client: &Client, method: &str, path: &str, token: &str, body: Value) -> Reply {
    let headers = [
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    let body = (!body.is_null()).then(|| body.to_string().into_bytes());
    client.send_with(method, path, &headers, body).await
}

async fn ok(client: &Client, method: &str, path: &str, token: &str, body: Value) -> Value {
    let reply = rest(client, method, path, token, body).await;
    assert!(reply.status < 300, "{method} {path}: {} {}", reply.status, reply.text());
    if reply.body.is_empty() {
        Value::Null
    } else {
        reply.json()
    }
}

async fn mcp(client: &Client, token: &str, method: &str, params: Value) -> Reply {
    let headers = [
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json, text/event-stream".to_string()),
        ("MCP-Protocol-Version".to_string(), "2025-06-18".to_string()),
    ];
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    client
        .send_with("POST", "/mcp", &headers, Some(body.to_string().into_bytes()))
        .await
}

/// A tool's result, or its error.
async fn tool(client: &Client, token: &str, name: &str, arguments: Value) -> Result<Value, Value> {
    let reply = mcp(
        client,
        token,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    assert_eq!(reply.status, 200, "{name}: {}", reply.text());
    let reply = reply.json();
    let result = &reply["result"];
    assert!(result.is_object(), "{name}: {reply}");
    match result["isError"] == true {
        true => Err(result["structuredContent"].clone()),
        false => Ok(result["structuredContent"].clone()),
    }
}

/// A space of the device's person with one board; their ids.
async fn space(client: &Client, device: &str, name: &str) -> (String, String) {
    let made = ok(client, "POST", "/api/v1/spaces", device, json!({"name": name})).await;
    let space = made["space_id"]
        .as_str()
        .or(made["id"].as_str())
        .expect("an id")
        .to_string();
    let columns: Vec<Value> = [
        "Backlog",
        "To Do",
        "In Progress",
        "Review",
        "Testing",
        "Blocked",
        "Done",
    ]
    .iter()
    .map(|name| json!({"name": name}))
    .collect();
    let list = ok(
        client,
        "POST",
        "/api/v1/lists",
        device,
        json!({"name": format!("{name} board"), "space_id": space, "columns": columns}),
    )
    .await;
    (space, list["id"].as_str().unwrap().to_string())
}

async fn task(client: &Client, token: &str, list: &str, title: &str) -> String {
    let made = ok(
        client,
        "POST",
        "/api/v1/tasks",
        token,
        json!({"title": title, "list_id": list}),
    )
    .await;
    made["task_id"]
        .as_str()
        .or(made["task"]["id"].as_str())
        .or(made["id"].as_str())
        .unwrap_or_else(|| panic!("no id: {made}"))
        .to_string()
}

fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        out.append_pair(key, value);
    }
    out.finish().into_bytes()
}

async fn posted(client: &Client, path: &str, pairs: &[(&str, &str)]) -> Reply {
    let kind = (
        "Content-Type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    );
    client.send_with("POST", path, &[kind], Some(form(pairs))).await
}

async fn register(client: &Client, name: &str) -> String {
    let made = client
        .post(
            "/oauth/register",
            None,
            json!({"client_name": name, "redirect_uris": [BACK]}),
        )
        .await;
    assert_eq!(made.status, 201, "{}", made.text());
    made.json()["client_id"].as_str().unwrap().to_string()
}

fn request(client_id: &str) -> Value {
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(ring::digest::digest(&ring::digest::SHA256, VERIFIER.as_bytes()).as_ref());
    json!({
        "response_type": "code", "client_id": client_id, "redirect_uri": BACK, "state": "st",
        "code_challenge": challenge, "code_challenge_method": "S256",
        "scope": "tasks:read tasks:write", "resource": MCP_URL,
    })
}

/// The person says yes on the website; the code the client gets.
async fn allow(client: &Client, device: &str, client_id: &str, mut decision: Value) -> String {
    decision["request"] = request(client_id);
    decision["allow"] = json!(true);
    let back = ok(client, "POST", "/api/v1/oauth/decision", device, decision).await;
    let back = url::Url::parse(back["redirect"].as_str().unwrap()).unwrap();
    let pairs: std::collections::HashMap<_, _> = back.query_pairs().into_owned().collect();
    assert_eq!(
        (pairs["state"].as_str(), pairs["iss"].as_str()),
        ("st", common::CLOUD_URL)
    );
    pairs["code"].clone()
}

async fn exchange(client: &Client, client_id: &str, code: &str) -> Reply {
    posted(
        client,
        "/oauth/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", client_id),
            ("redirect_uri", BACK),
            ("code_verifier", VERIFIER),
            ("resource", MCP_URL),
        ],
    )
    .await
}

/// A whole sign-in of a new client: its access and refresh tokens, and its own id.
async fn connect(client: &Client, device: &str, name: &str, decision: Value) -> (String, String, String) {
    let client_id = register(client, name).await;
    let code = allow(client, device, &client_id, decision).await;
    let tokens = exchange(client, &client_id, &code).await;
    assert_eq!(tokens.status, 200, "{}", tokens.text());
    let tokens = tokens.json();
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let me = tool(client, &access, "get_connection", json!({})).await.unwrap();
    (
        access,
        tokens["refresh_token"].as_str().unwrap().to_string(),
        me["integration_id"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn an_outside_client_finds_the_server_and_a_person_lets_it_in() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (home, board) = space(&client, &device, "Work").await;

    // 401 says where to look; from there to the authorization server.
    let refused = client
        .request(
            "POST",
            "/mcp",
            None,
            Some(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_vec()),
        )
        .await;
    assert_eq!(refused.status, 401);
    let challenge = refused.headers["www-authenticate"].to_str().unwrap();
    assert!(
        challenge.contains("https://mcp.example.test/.well-known/oauth-protected-resource/mcp"),
        "{challenge}"
    );
    // A client asks for what it reads here: without the second one no person could let it change tasks.
    assert!(challenge.contains("scope=\"tasks:read tasks:write\""), "{challenge}");
    let resource = client
        .get("/.well-known/oauth-protected-resource/mcp", None)
        .await
        .json();
    assert_eq!(resource["resource"], MCP_URL);
    assert_eq!(resource["authorization_servers"], json!([common::CLOUD_URL]));
    let server = client.get("/.well-known/oauth-authorization-server", None).await.json();
    assert_eq!(server["issuer"], common::CLOUD_URL);
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(server["client_id_metadata_document_supported"], true);

    // The browser goes on to the website, which is told who asks. No page here takes a sign-in code.
    let client_id = register(&client, "Test client").await;
    let asked = request(&client_id);
    let pairs: Vec<(&str, &str)> = asked
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str().unwrap()))
        .collect();
    let query = String::from_utf8(form(&pairs)).unwrap();
    let sent = client.get(&format!("/oauth/authorize?{query}"), None).await;
    assert_eq!(sent.status, 303, "{}", sent.text());
    let to = sent.headers["location"].to_str().unwrap();
    assert!(
        to.starts_with(&format!("{}/connect#response_type=code", common::CLOUD_URL)),
        "{to}"
    );
    assert_eq!(posted(&client, "/oauth/authorize", &pairs).await.status, 405);
    // An address the client never registered is not answered at all.
    let mut foreign = asked.clone();
    foreign["redirect_uri"] = json!("https://evil.example/cb");
    let refused = rest(
        &client,
        "POST",
        "/api/v1/oauth/request",
        &device,
        json!({"request": foreign}),
    )
    .await;
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["error"]["redirect"], Value::Null);
    // Nor is one for another server's tokens let through.
    let mut other = asked.clone();
    other["resource"] = json!("https://elsewhere.example/mcp");
    let refused = rest(
        &client,
        "POST",
        "/api/v1/oauth/request",
        &device,
        json!({"request": other}),
    )
    .await;
    assert_eq!(refused.status, 400);

    let seen = ok(
        &client,
        "POST",
        "/api/v1/oauth/request",
        &device,
        json!({"request": asked}),
    )
    .await;
    assert_eq!(seen["client"]["name"], "Test client");
    assert_eq!(seen["client"]["returns_to"], "127.0.0.1");
    // No: the client hears it.
    let no = ok(
        &client,
        "POST",
        "/api/v1/oauth/decision",
        &device,
        json!({"request": asked, "allow": false}),
    )
    .await;
    assert!(no["redirect"].as_str().unwrap().contains("error=access_denied"));

    // Yes, with one space.
    let code = allow(
        &client,
        &device,
        &client_id,
        json!({"write": true, "spaces": [{"space_id": home, "access": "write"}]}),
    )
    .await;
    let tokens = exchange(&client, &client_id, &code).await.json();
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let made = tool(
        &client,
        &access,
        "create_task",
        json!({"title": "From outside", "list_id": board, "request_id": "r-1"}),
    )
    .await
    .unwrap();
    let again = tool(
        &client,
        &access,
        "create_task",
        json!({"title": "From outside", "list_id": board, "request_id": "r-1"}),
    )
    .await
    .unwrap();
    assert_eq!(made["task_id"], again["task_id"]);
    // Not for REST, and no integration manages integrations.
    assert_eq!(client.get("/api/v1/me", Some(&access)).await.status, 401);

    // A code that comes back was stolen: what it gave ends.
    let replay = exchange(&client, &client_id, &code).await;
    assert_eq!(replay.json()["error"], "invalid_grant");
    assert_eq!(mcp(&client, &access, "tools/list", json!({})).await.status, 401);
}

#[tokio::test]
async fn refresh_tokens_turn_over_and_a_copied_one_ends_the_connection() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let client_id = register(&client, "Client").await;
    let code = allow(&client, &device, &client_id, json!({"write": false})).await;
    let first = exchange(&client, &client_id, &code).await.json();
    assert_eq!(first["scope"], "tasks:read");
    let refresh = |token: Value, scope: &'static str| {
        let (client, client_id) = (client.clone(), client_id.clone());
        async move {
            posted(
                &client,
                "/oauth/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", token.as_str().unwrap()),
                    ("client_id", &client_id),
                    ("scope", scope),
                ],
            )
            .await
        }
    };
    // Never more than was given.
    let more = refresh(first["refresh_token"].clone(), "tasks:read tasks:write").await;
    assert_eq!(more.json()["error"], "invalid_scope");
    // Two at once: one pair.
    let (a, b) = tokio::join!(
        refresh(first["refresh_token"].clone(), ""),
        refresh(first["refresh_token"].clone(), "")
    );
    let mut answers = [a.status, b.status];
    answers.sort();
    assert_eq!(answers, [200, 400]);
    let second = if a.status == 200 { a.json() } else { b.json() };
    let access = second["access_token"].as_str().unwrap();
    assert_eq!(mcp(&client, access, "tools/list", json!({})).await.status, 200);
    // The old one much later: someone copied it.
    hub.hub
        .db()
        .await
        .unwrap()
        .execute("UPDATE oauth_tokens SET used_ms = 1 WHERE used_ms IS NOT NULL", ())
        .await
        .unwrap();
    assert_eq!(refresh(first["refresh_token"].clone(), "").await.status, 400);
    assert_eq!(mcp(&client, access, "tools/list", json!({})).await.status, 401);
    assert_eq!(refresh(second["refresh_token"].clone(), "").await.status, 400);
}

/// Every way in that could tell of something hidden.
async fn knows_nothing(client: &Client, token: &str, secret: &[&str], space: &str, list: &str, task: &str) {
    for (name, arguments) in [
        ("get_connection", json!({})),
        ("list_spaces", json!({})),
        ("team_overview", json!({})),
        ("list_lists", json!({})),
        ("list_tasks", json!({})),
        ("list_tasks", json!({"query": "Secret"})),
        ("list_tasks", json!({"list_id": list})),
        ("list_tasks", json!({"space_id": space})),
        ("list_people", json!({})),
        ("list_personal_plan", json!({})),
        ("list_agents", json!({})),
        ("list_comments", json!({"task_id": task})),
        ("get_task", json!({"task_id": task})),
        ("get_task_history", json!({"task_id": task})),
        ("get_statistics", json!({"space_id": space})),
        ("complete_task", json!({"task_id": task})),
        ("claim_task", json!({"task_id": task})),
        ("set_task_status", json!({"task_id": task, "status": "done"})),
        ("add_comment", json!({"task_id": task, "text": "x"})),
        ("set_my_day", json!({"task_id": task, "my_day": true})),
        ("create_task", json!({"title": "x", "list_id": list})),
        ("create_list", json!({"name": "x", "space_id": space})),
        ("update_list", json!({"list_id": list, "name": "x"})),
    ] {
        let reply = mcp(
            client,
            token,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await;
        let mut text = reply.text();
        // The ids it asked with itself may come back in an error.
        if reply.json()["result"]["isError"] == true {
            text = text.replace(space, "").replace(list, "").replace(task, "");
        }
        for word in secret.iter().chain([&space, &list, &task]) {
            assert!(!text.contains(*word), "{name} tells of {word}: {text}");
        }
    }
    // A known id answers just as one that never was.
    for name in [
        "get_task",
        "complete_task",
        "delete_task",
        "claim_task",
        "list_comments",
    ] {
        let known = tool(client, token, name, json!({"task_id": task})).await.unwrap_err();
        let unknown = tool(
            client,
            token,
            name,
            json!({"task_id": "0123456789abcdef0123456789abcdef"}),
        )
        .await
        .unwrap_err();
        assert_eq!(known, unknown, "{name}");
    }
    let known = tool(client, token, "get_statistics", json!({"space_id": space}))
        .await
        .unwrap_err();
    let unknown = tool(client, token, "get_statistics", json!({"space_id": "0123456789ab"}))
        .await
        .unwrap_err();
    assert_eq!(known, unknown);
}

#[tokio::test]
async fn a_space_not_given_is_not_there() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (open, open_board) = space(&client, &device, "Open").await;
    let (hidden, hidden_board) = space(&client, &device, "Secret").await;
    let seen = task(&client, &device, &open_board, "Plain").await;
    let secret = task(&client, &device, &hidden_board, "Secret plan").await;

    // A new connection is given nothing by itself.
    let (bare, _, _) = connect(&client, &device, "Bare", json!({"write": true})).await;
    let spaces = tool(&client, &bare, "list_lists", json!({})).await.unwrap();
    assert_eq!(spaces["lists"], json!([]), "{spaces}");
    knows_nothing(
        &client,
        &bare,
        &["Secret board", "Secret plan"],
        &hidden,
        &hidden_board,
        &secret,
    )
    .await;

    // Nor is an API token.
    let made = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "key", "scopes": ["tasks:read", "tasks:write"]}),
    )
    .await;
    let key = made["token"].as_str().unwrap().to_string();
    knows_nothing(
        &client,
        &key,
        &["Secret board", "Secret plan"],
        &hidden,
        &hidden_board,
        &secret,
    )
    .await;
    for path in [
        format!("/api/v1/tasks/{secret}"),
        format!("/api/v1/tasks/{secret}/history"),
        format!("/api/v1/spaces/{hidden}/statistics"),
    ] {
        assert_eq!(client.get(&path, Some(&key)).await.status, 404, "{path}");
    }
    // It neither manages integrations nor makes another, wider token.
    for (method, path, body) in [
        ("GET", "/api/v1/integrations".to_string(), Value::Null),
        (
            "PATCH",
            format!("/api/v1/integrations/{}", made["id"].as_str().unwrap()),
            json!({"all_spaces": true}),
        ),
        (
            "PUT",
            format!("/api/v1/spaces/{hidden}/integrations"),
            json!({"mine": "write"}),
        ),
        (
            "POST",
            "/api/v1/tokens".to_string(),
            json!({"name": "wider", "scopes": ["tasks:read"], "all_spaces": true}),
        ),
        (
            "POST",
            "/api/v1/oauth/request".to_string(),
            json!({"request": request("x")}),
        ),
    ] {
        let reply = rest(&client, method, &path, &key, body).await;
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
    }

    let (some, _, _) = connect(
        &client,
        &device,
        "Some",
        json!({"write": true, "spaces": [{"space_id": open, "access": "write"}]}),
    )
    .await;
    knows_nothing(
        &client,
        &some,
        &["Secret board", "Secret plan"],
        &hidden,
        &hidden_board,
        &secret,
    )
    .await;
    let tasks = tool(&client, &some, "list_tasks", json!({})).await.unwrap();
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(tasks["tasks"][0]["id"], seen.as_str());
    let numbers = tool(&client, &some, "get_statistics", json!({"space_id": open}))
        .await
        .unwrap();
    assert_eq!(numbers["tasks"]["total"], 1, "{numbers}");
    // A task cannot be carried off to a hidden board, nor one from there.
    let moved = tool(
        &client,
        &some,
        "update_task",
        json!({"task_id": seen, "list_id": hidden_board}),
    )
    .await;
    assert!(moved.is_err());
    // It does not decide who is in a space, nor takes a board away; those tools are not offered.
    for (name, arguments) in [
        ("delete_list", json!({"list_id": open_board})),
        (
            "create_invite",
            json!({"space_id": open, "email": "x@example.test", "role": "editor"}),
        ),
        ("create_space", json!({"name": "Mine"})),
    ] {
        assert!(tool(&client, &some, name, arguments).await.is_err(), "{name}");
    }
    let offered = mcp(&client, &some, "tools/list", json!({})).await.text();
    assert!(
        !offered.contains(r#""type":["#),
        "one type each: some clients know no other"
    );
    assert!(!offered.contains("\"delete_list\"") && offered.contains("\"claim_task\""));
    // The person's own app sees it all.
    assert_eq!(
        client
            .get(&format!("/api/v1/tasks/{secret}"), Some(&device))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn one_board_of_a_space_and_reading_only() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (home, first) = space(&client, &device, "Work").await;
    let second = ok(
        &client,
        "POST",
        "/api/v1/lists",
        &device,
        json!({"name": "Other board", "space_id": home}),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let here = task(&client, &device, &first, "Here").await;
    let there = task(&client, &device, &second, "There").await;
    // One board only.
    let (board, _, _) = connect(
        &client,
        &device,
        "Board",
        json!({"write": true, "spaces": [{"space_id": home, "list_id": first, "access": "write"}]}),
    )
    .await;
    assert!(
        tool(&client, &board, "get_task", json!({"task_id": here}))
            .await
            .is_ok()
    );
    assert!(
        tool(&client, &board, "get_task", json!({"task_id": there}))
            .await
            .is_err()
    );
    let numbers = tool(&client, &board, "get_statistics", json!({"space_id": home}))
        .await
        .unwrap();
    assert_eq!(numbers["tasks"]["total"], 1, "{numbers}");
    // The whole space to read but for one board.
    let (reader, _, _) = connect(
        &client,
        &device,
        "Reader",
        json!({"write": true, "spaces": [
            {"space_id": home, "access": "read"},
            {"space_id": home, "list_id": second, "access": "off"},
        ]}),
    )
    .await;
    assert!(
        tool(&client, &reader, "get_task", json!({"task_id": here}))
            .await
            .is_ok()
    );
    assert!(
        tool(&client, &reader, "get_task", json!({"task_id": there}))
            .await
            .is_err()
    );
    for (name, arguments) in [
        ("complete_task", json!({"task_id": here})),
        ("delete_task", json!({"task_id": here})),
        ("add_comment", json!({"task_id": here, "text": "x"})),
        ("claim_task", json!({"task_id": here})),
        ("set_task_details", json!({"task_id": here, "priority": "P0"})),
        ("create_task", json!({"title": "x", "list_id": first})),
    ] {
        assert!(tool(&client, &reader, name, arguments).await.is_err(), "{name}");
    }
    // A connection that only reads: 403 with what to ask for, whatever spaces it has.
    let (scoped, _, id) = connect(&client, &device, "Scoped", json!({"write": false, "all_spaces": true})).await;
    let refused = mcp(
        &client,
        &scoped,
        "tools/call",
        json!({"name": "complete_task", "arguments": {"task_id": here}}),
    )
    .await;
    assert_eq!(refused.status, 403);
    assert!(
        refused.headers["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("insufficient_scope")
    );
    // It cannot give itself more; the person can, and the token it has is enough.
    let path = format!("/api/v1/integrations/{id}");
    let own = rest(&client, "PATCH", &path, &scoped, json!({"access": "write"})).await;
    assert_eq!(own.status, 401);
    ok(&client, "PATCH", &path, &device, json!({"access": "write"})).await;
    let done = tool(&client, &scoped, "complete_task", json!({"task_id": here})).await;
    assert!(done.is_ok(), "{done:?}");
    // Taken back, it only reads again.
    ok(&client, "PATCH", &path, &device, json!({"access": "read"})).await;
    let reopen = json!({"name": "reopen_task", "arguments": {"task_id": here}});
    let again = mcp(&client, &scoped, "tools/call", reopen).await;
    assert_eq!(again.status, 403);
    // An API key made only to read is raised the same way.
    let key = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "Key", "scopes": ["tasks:read"], "all_spaces": true}),
    )
    .await;
    let (key, id) = (key["token"].as_str().unwrap(), key["id"].as_str().unwrap());
    let refused = tool(&client, key, "reopen_task", json!({"task_id": here})).await;
    assert_eq!(refused.unwrap_err()["error"]["code"], "insufficient_scope");
    let path = format!("/api/v1/integrations/{id}");
    ok(&client, "PATCH", &path, &device, json!({"access": "write"})).await;
    let done = tool(&client, key, "reopen_task", json!({"task_id": here})).await;
    assert!(done.is_ok(), "{done:?}");
}

#[tokio::test]
async fn what_is_taken_back_is_gone_with_the_next_request() {
    let hub = cloud().await;
    let client = hub.client();
    let (a, owner) = person(&hub, "a@example.test").await;
    let (b, member) = person(&hub, "b@example.test").await;
    let (home, board) = space(&client, &owner, "Work").await;
    let id = task(&client, &owner, &board, "Shared").await;
    {
        let mut db = hub.hub.db().await.unwrap();
        db.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'editor')",
            [&home, &b],
        )
        .await
        .unwrap();
    }
    let decision = json!({"write": true, "all_spaces": true});
    let (of_a, _, _) = connect(&client, &owner, "A's", decision.clone()).await;
    let (of_b, refresh_b, id_b) = connect(&client, &member, "B's", decision).await;
    let sees = async |token: &str| tool(&client, token, "get_task", json!({"task_id": id})).await.is_ok();
    let writes = async |token: &str| {
        tool(
            &client,
            token,
            "set_task_details",
            json!({"task_id": id, "priority": "P1"}),
        )
        .await
        .is_ok()
    };
    assert!(sees(&of_a).await && sees(&of_b).await && writes(&of_b).await);
    let path = format!("/api/v1/spaces/{home}/integrations");

    // The owner lets integrations only read there: for everyone, at once.
    ok(&client, "PUT", &path, &owner, json!({"policy": "read"})).await;
    assert!(sees(&of_b).await && !writes(&of_b).await && !writes(&of_a).await);
    // A member cannot give what the owner forbids, nor change the policy.
    assert_eq!(
        rest(&client, "PUT", &path, &member, json!({"policy": "write"}))
            .await
            .status,
        403
    );
    let wider = rest(
        &client,
        "PATCH",
        &format!("/api/v1/integrations/{id_b}"),
        &member,
        json!({"spaces": [{"space_id": home, "access": "write"}]}),
    )
    .await;
    assert_eq!(wider.status, 403);
    ok(&client, "PUT", &path, &owner, json!({"policy": "off"})).await;
    assert!(!sees(&of_a).await && !sees(&of_b).await);
    knows_nothing(&client, &of_b, &["Work board", "Shared"], &home, &board, &id).await;
    // Their own apps go on, and nothing was lost.
    for device in [&owner, &member] {
        assert_eq!(
            client.get(&format!("/api/v1/tasks/{id}"), Some(device)).await.status,
            200
        );
    }
    ok(&client, "PUT", &path, &owner, json!({"policy": "write"})).await;
    assert!(writes(&of_b).await);

    // A member's own limit is theirs alone.
    ok(&client, "PUT", &path, &member, json!({"mine": "off"})).await;
    assert!(!sees(&of_b).await && sees(&of_a).await);
    ok(&client, "PUT", &path, &member, json!({"mine": "write"})).await;

    // The person's role caps it too: a viewer's agent only reads, and one who left sees nothing.
    let role = async |role: &str| {
        let mut db = hub.hub.db().await.unwrap();
        db.execute(
            "UPDATE space_members SET role = ? WHERE space_id = ? AND user_id = ?",
            [role, &home, &b],
        )
        .await
        .unwrap();
    };
    role("viewer").await;
    assert!(sees(&of_b).await && !writes(&of_b).await);
    role("editor").await;
    assert!(writes(&of_b).await);

    // Nobody disconnects another's integration; its own person does, in the middle of its work.
    let path = format!("/api/v1/integrations/{id_b}");
    assert_eq!(rest(&client, "DELETE", &path, &owner, Value::Null).await.status, 404);
    let mine = ok(&client, "GET", "/api/v1/integrations", &member, Value::Null).await;
    assert_eq!(mine["integrations"].as_array().unwrap().len(), 1);
    assert_eq!(mine["mcp_url"], MCP_URL);
    let log = ok(&client, "GET", &format!("{path}/log"), &member, Value::Null).await;
    assert!(
        log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["action"] == "details_changed" && entry["task_title"] == "Shared"),
        "{log}"
    );
    ok(&client, "DELETE", &path, &member, Value::Null).await;
    assert_eq!(mcp(&client, &of_b, "tools/list", json!({})).await.status, 401);
    assert_eq!(
        posted(
            &client,
            "/oauth/token",
            &[("grant_type", "refresh_token"), ("refresh_token", &refresh_b)]
        )
        .await
        .status,
        400
    );
    assert!(sees(&of_a).await);

    // Out of the space: the agent with its person.
    let (of_b, _, _) = connect(&client, &member, "B's", json!({"write": true, "all_spaces": true})).await;
    assert!(sees(&of_b).await);
    ok(
        &client,
        "DELETE",
        &format!("/api/v1/spaces/{home}/members/{b}"),
        &owner,
        Value::Null,
    )
    .await;
    assert!(!sees(&of_b).await);
    let _ = a;
}

#[tokio::test]
async fn several_agents_share_a_board_and_never_a_task() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (home, board) = space(&client, &device, "Dev").await;
    let given = json!({"write": true, "spaces": [{"space_id": home, "access": "write"}]});
    let mut agents = Vec::new();
    for index in 0..6 {
        agents.push(connect(&client, &device, &format!("Agent {index}"), given.clone()).await);
    }
    let id = task(&client, &device, &board, "One for all").await;

    // All at once: one gets it.
    let tries = agents.iter().map(|(token, _, _)| {
        let (client, token, id) = (client.clone(), token.clone(), id.clone());
        tokio::spawn(async move {
            tool(&client, &token, "claim_task", json!({"task_id": id}))
                .await
                .is_ok()
        })
    });
    let tries: Vec<_> = tries.collect();
    let mut got = Vec::new();
    for attempt in tries {
        got.push(attempt.await.unwrap());
    }
    assert_eq!(got.iter().filter(|got| **got).count(), 1, "{got:?}");
    let holder = got.iter().position(|got| *got).unwrap();
    let other = (holder + 1) % agents.len();
    let (mine, theirs) = (agents[holder].0.as_str(), agents[other].0.as_str());
    let now = tool(&client, mine, "get_task", json!({"task_id": id})).await.unwrap();
    assert_eq!(now["work"]["agent"]["id"], agents[holder].2.as_str(), "{now}");
    let column_of = |task: &Value, lists: &Value| {
        let columns = lists["lists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|list| list["id"] == board.as_str())
            .unwrap()["columns"]
            .clone();
        columns
            .as_array()
            .unwrap()
            .iter()
            .find(|column| column["id"] == task["column_id"])
            .map(|column| column["name"].as_str().unwrap().to_string())
    };
    let lists = tool(&client, mine, "list_lists", json!({})).await.unwrap();
    assert_eq!(column_of(&now, &lists).as_deref(), Some("In Progress"));

    // Another agent leaves it alone, but may say something.
    for (name, arguments) in [
        ("claim_task", json!({"task_id": id})),
        ("release_task", json!({"task_id": id})),
        ("set_task_status", json!({"task_id": id, "status": "done"})),
        ("complete_task", json!({"task_id": id})),
        ("delete_task", json!({"task_id": id})),
        ("set_task_details", json!({"task_id": id, "agent_id": agents[other].2})),
    ] {
        assert!(tool(&client, theirs, name, arguments).await.is_err(), "{name}");
    }
    tool(
        &client,
        theirs,
        "add_comment",
        json!({"task_id": id, "text": "Careful"}),
    )
    .await
    .unwrap();
    let free = tool(
        &client,
        theirs,
        "list_tasks",
        json!({"agent": "none", "space_id": home}),
    )
    .await
    .unwrap();
    assert_eq!(free["tasks"], json!([]));
    let own = tool(&client, mine, "list_tasks", json!({"agent": "me"})).await.unwrap();
    assert_eq!(own["tasks"].as_array().unwrap().len(), 1);

    // The work goes through the board.
    tool(
        &client,
        mine,
        "add_task_link",
        json!({"task_id": id, "kind": "pull_request", "url": "https://github.com/ondaero/ondaero-hub/pull/1", "title": "PR"}),
    )
    .await
    .unwrap();
    assert!(
        tool(
            &client,
            mine,
            "add_task_link",
            json!({"task_id": id, "kind": "other", "url": "javascript:alert(1)"})
        )
        .await
        .is_err()
    );
    tool(
        &client,
        mine,
        "add_test_report",
        json!({"task_id": id, "outcome": "passed", "summary": "cargo test: all passed"}),
    )
    .await
    .unwrap();
    let no_reason = tool(
        &client,
        mine,
        "set_task_status",
        json!({"task_id": id, "status": "blocked"}),
    )
    .await;
    assert!(no_reason.is_err());
    let blocked = tool(
        &client,
        mine,
        "set_task_status",
        json!({"task_id": id, "status": "blocked", "reason": "No key"}),
    )
    .await
    .unwrap();
    assert_eq!(blocked["work"]["blocked"], "No key");
    assert_eq!(column_of(&blocked, &lists).as_deref(), Some("Blocked"));
    let done = tool(
        &client,
        mine,
        "set_task_status",
        json!({"task_id": id, "status": "done"}),
    )
    .await
    .unwrap();
    assert_eq!(column_of(&done, &lists).as_deref(), Some("Done"));
    assert_eq!(done["work"]["blocked"], Value::Null);
    assert_eq!(done["work"]["links"].as_array().unwrap().len(), 1);
    assert_eq!(done["work"]["reports"][0]["outcome"], "passed");
    let numbers = tool(&client, theirs, "get_statistics", json!({"space_id": home}))
        .await
        .unwrap();
    assert_eq!(
        (&numbers["tasks"]["total"], &numbers["tasks"]["done"]),
        (&json!(1), &json!(1))
    );
    let history = tool(&client, theirs, "get_task_history", json!({"task_id": id}))
        .await
        .unwrap();
    assert!(
        history["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["action"] == "claimed")
    );

    // A claim runs out; a person's choice does not, and a person may always change it.
    let id = task(&client, &device, &board, "Second").await;
    tool(&client, mine, "claim_task", json!({"task_id": id, "lease_minutes": 1}))
        .await
        .unwrap();
    hub.hub
        .db()
        .await
        .unwrap()
        .execute("UPDATE task_work SET lease_until_ms = 1", ())
        .await
        .unwrap();
    tool(&client, theirs, "claim_task", json!({"task_id": id}))
        .await
        .unwrap();
    ok(
        &client,
        "PATCH",
        &format!("/api/v1/tasks/{id}/work"),
        &device,
        json!({"agent_id": agents[holder].2, "priority": "P0", "acceptance": "It works"}),
    )
    .await;
    assert!(
        tool(&client, theirs, "claim_task", json!({"task_id": id}))
            .await
            .is_err()
    );
    let urgent = tool(&client, mine, "list_tasks", json!({"priority": "P0", "agent": "me"}))
        .await
        .unwrap();
    assert_eq!(urgent["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(urgent["tasks"][0]["work"]["acceptance"], "It works");

    // The same board twice is one board.
    let again = tool(
        &client,
        mine,
        "create_list",
        json!({"name": "Dev board", "space_id": home}),
    )
    .await
    .unwrap();
    assert_eq!((&again["id"], &again["created"]), (&json!(board), &json!(false)));

    // Two edits from the same version: the second is told, not lost.
    let version = tool(&client, mine, "get_task", json!({"task_id": id})).await.unwrap()["version"].clone();
    let edit = |title: &str| json!({"task_id": id, "title": title, "expected_version": version});
    tool(&client, mine, "update_task", edit("First")).await.unwrap();
    assert!(tool(&client, mine, "update_task", edit("Late")).await.is_err());
}

#[tokio::test]
async fn an_agent_makes_a_space_only_where_the_person_allows_it() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (_, _) = space(&client, &device, "Private").await;
    let (maker, _, _) = connect(&client, &device, "Maker", json!({"write": true, "create_spaces": true})).await;
    let made = tool(&client, &maker, "create_space", json!({"name": "Ondaero Development"}))
        .await
        .unwrap();
    let home = made["space_id"].as_str().or(made["id"].as_str()).unwrap().to_string();
    let board = tool(
        &client,
        &maker,
        "create_list",
        json!({"name": "Web", "space_id": home, "columns": [{"name": "Backlog"}, {"name": "Done"}]}),
    )
    .await
    .unwrap();
    assert_eq!(board["columns"].as_array().unwrap().len(), 2, "{board}");
    let spaces = tool(&client, &maker, "list_spaces", json!({}))
        .await
        .unwrap()
        .to_string();
    assert!(spaces.contains("Ondaero Development") && !spaces.contains("Private"));
}

#[tokio::test]
async fn an_assistant_deletes_only_the_requested_task() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (home, board) = space(&client, &device, "Work").await;
    let (access, _, _) = connect(
        &client,
        &device,
        "Assistant",
        json!({"write": true, "spaces": [{"space_id": home, "access": "write"}]}),
    )
    .await;
    let catalog = mcp(&client, &access, "tools/list", json!({})).await.json();
    let delete = catalog["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "delete_task")
        .unwrap();
    assert_eq!(delete["annotations"]["destructiveHint"], true);
    assert_eq!(delete["annotations"]["readOnlyHint"], false);
    let keep = task(&client, &device, &board, "Keep").await;
    let made = tool(
        &client,
        &access,
        "create_task",
        json!({"title":"Temporary","list_id":board}),
    )
    .await
    .unwrap();
    let id = made["task_id"].as_str().unwrap();
    let args = json!({"task_id": id});
    for invalid in [json!({}), json!({"task_id": id, "list_id": board})] {
        assert!(tool(&client, &access, "delete_task", invalid).await.is_err());
    }
    let (reader, _, _) = connect(&client, &device, "Reader", json!({"write":false,"all_spaces":true})).await;
    let refused = mcp(
        &client,
        &reader,
        "tools/call",
        json!({"name":"delete_task","arguments":args}),
    )
    .await;
    assert_eq!(refused.status, 403);
    assert!(tool(&client, &access, "get_task", args.clone()).await.is_ok());
    let deleted = tool(&client, &access, "delete_task", args.clone()).await.unwrap();
    assert_eq!(deleted, json!({"task_id": id, "deleted": true}));
    let missing = tool(&client, &access, "get_task", args.clone()).await.unwrap_err();
    assert_eq!(tool(&client, &access, "delete_task", args).await.unwrap_err(), missing);
    assert_eq!(
        client.get(&format!("/api/v1/tasks/{id}"), Some(&device)).await.status,
        404
    );
    assert!(
        tool(&client, &access, "get_task", json!({"task_id": keep}))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_mad_agent_is_slowed_down() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (home, board) = space(&client, &device, "Work").await;
    let made = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "Mad", "scopes": ["tasks:read", "tasks:write"], "spaces": [{"space_id": home, "access": "write"}]}),
    )
    .await;
    let agent = made["token"].as_str().unwrap().to_string();
    let mut gone = 0;
    for index in 0..32 {
        let id = task(&client, &device, &board, &format!("T{index}")).await;
        let path = format!("/api/v1/tasks/{id}");
        let deleted = if index % 2 == 0 {
            tool(&client, &agent, "delete_task", json!({"task_id":id}))
                .await
                .is_ok()
        } else {
            rest(&client, "DELETE", &path, &agent, Value::Null).await.status == 204
        };
        assert_eq!(deleted, index < 30);
        if deleted {
            gone += 1;
        }
    }
    assert_eq!(gone, 30);
    let mut last = 0;
    for _ in 0..260 {
        last = mcp(&client, &agent, "tools/list", json!({})).await.status;
        if last == 429 {
            break;
        }
    }
    assert_eq!(last, 429);
    // The person's own app is not.
    assert_eq!(client.get("/api/v1/me", Some(&device)).await.status, 200);
}

#[tokio::test]
async fn what_the_security_review_found_stays_fixed() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "ann@example.test").await;
    let (one, list) = space(&client, &device, "One").await;
    space(&client, &device, "Two").await;

    // A new cloud token with everything is still no person: it manages nobody and keeps the address as it is.
    let made = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "All", "scopes": ["tasks:read", "tasks:write"], "all_spaces": true}),
    )
    .await;
    let (id, token) = (made["id"].as_str().unwrap(), made["token"].as_str().unwrap());
    let changed = rest(
        &client,
        "PATCH",
        "/api/v1/me",
        token,
        json!({"email": "thief@example.test"}),
    )
    .await;
    assert_eq!(changed.status, 403);

    // One from before, narrowed to a space, stops being "as the person themselves".
    {
        let mut db = hub.db().await;
        db.execute("UPDATE integrations SET access = 'full' WHERE id = ?", [id])
            .await
            .unwrap();
    }
    let changed = rest(
        &client,
        "PATCH",
        "/api/v1/me",
        token,
        json!({"email": "thief@example.test"}),
    )
    .await;
    assert_eq!(changed.status, 403);
    let path = format!("/api/v1/integrations/{id}");
    ok(
        &client,
        "PATCH",
        &path,
        &device,
        json!({"all_spaces": false, "spaces": [{"space_id": one, "access": "write"}]}),
    )
    .await;
    assert_eq!(
        rest(&client, "GET", "/api/v1/tokens", token, Value::Null).await.status,
        200
    );
    assert_eq!(
        rest(&client, "PATCH", "/api/v1/me", token, json!({"name": "Thief"}))
            .await
            .status,
        403
    );

    // A space cannot be closed next to "all spaces" and stay open.
    let both = json!({"all_spaces": true, "spaces": [{"space_id": one, "access": "off"}]});
    assert_eq!(rest(&client, "PATCH", &path, &device, both).await.status, 422);

    // An agent never keeps a task for good, and no link hides where it goes.
    let task = task(&client, token, &list, "Mine").await;
    let mine = tool(
        &client,
        token,
        "set_task_details",
        json!({"task_id": task, "agent_id": id}),
    )
    .await
    .unwrap();
    assert!(mine["work"]["lease_until"].is_string(), "{mine}");
    let link = json!({"task_id": task, "kind": "other", "url": "https://:github.com@evil.example/"});
    assert!(tool(&client, token, "add_task_link", link).await.is_err());
}

#[tokio::test]
async fn manual_column_order_is_scoped_and_repeatable() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "order@example.test").await;
    let (space_id, list) = space(&c, &device, "Board").await;
    let (_, private) = space(&c, &device, "Private").await;
    let hidden = task(&c, &device, &private, "Secret").await;
    let id = task(&c, &device, &list, "Card").await;
    let grants = json!({"write":true,"spaces":[{"space_id":space_id,"access":"write"}]});
    let (me, _, _) = connect(&c, &device, "Order", grants).await;
    for (name, args) in [
        ("set_task_rank", json!({"task_id":hidden,"rank":"A"})),
        ("set_list_sort", json!({"list_id":private,"sort":"manual"})),
    ] {
        assert_eq!(
            tool(&c, &me, name, args).await.unwrap_err()["error"]["code"],
            "not_found"
        );
    }
    let rank = json!({"task_id":id,"rank":"0001V"});
    for changed in [true, false] {
        let result = tool(&c, &me, "set_task_rank", rank.clone()).await.unwrap();
        assert_eq!(result["changed"], changed);
    }
    for args in [
        json!({"task_id":id}),
        json!({"task_id":id,"rank":"00"}),
        json!({"task_id":id,"rank":"B","column_id":"other"}),
    ] {
        assert!(tool(&c, &me, "set_task_rank", args).await.is_err());
    }
    let card = tool(&c, &me, "get_task", json!({"task_id":id})).await.unwrap();
    assert_eq!(card["rank"], "0001V");
    assert_eq!(card["list_id"], list);
    tool(&c, &me, "set_list_sort", json!({"list_id":list,"sort":"manual"}))
        .await
        .unwrap();
    let prefs = tool(&c, &me, "get_task_order", json!({})).await.unwrap();
    assert_eq!(prefs["sorts"][list.as_str()], "manual");
    assert!(prefs["sorts"].get(private.as_str()).is_none());
    tool(&c, &me, "set_task_rank", json!({"task_id":id,"rank":null}))
        .await
        .unwrap();
    assert!(tool(&c, &me, "get_task", json!({"task_id":id})).await.unwrap()["rank"].is_null());
}

#[tokio::test]
async fn planning_batches_steps_and_confirmation() {
    let hub = cloud().await;
    let c = hub.client();
    let (owner, device) = person(&hub, "planner@example.test").await;
    let (space_id, list) = space(&c, &device, "Planning").await;
    let (closed, private) = space(&c, &device, "Private").await;
    let secret = task(&c, &device, &private, "Hidden").await;
    let grants = json!({"write":true,"spaces":[{"space_id":space_id,"access":"write"}]});
    let (me, _, _) = connect(&c, &device, "Planning", grants.clone()).await;
    let (other, _, _) = connect(&c, &device, "Another", grants).await;
    for (name, args) in [
        (
            "create_subtasks",
            json!({"task_id":secret,"expected_version":1,"subtasks":[{"title":"X"}]}),
        ),
        (
            "update_subtask",
            json!({"task_id":secret,"expected_version":1,"subtask_id":"s","done":true}),
        ),
        (
            "update_task_preview",
            json!({"tasks":[{"task_id":secret,"expected_version":1,"title":"No"}]}),
        ),
        (
            "create_lists",
            json!({"lists":[{"space_id":space_id,"name":"Rollback"},{"space_id":closed,"name":"No"}]}),
        ),
        (
            "create_tasks",
            json!({"tasks":[{"list_id":list,"title":"Rollback"},{"list_id":private,"title":"No"}]}),
        ),
    ] {
        let error = tool(&c, &me, name, args).await.unwrap_err();
        assert_eq!(error["error"]["code"], "not_found", "{name} {error}");
    }
    assert!(
        !tool(&c, &me, "list_lists", json!({}))
            .await
            .unwrap()
            .to_string()
            .contains("Rollback")
    );
    assert_eq!(
        tool(&c, &me, "list_tasks", json!({})).await.unwrap()["tasks"],
        json!([])
    );
    let lists = tool(&c, &me, "list_lists", json!({})).await.unwrap();
    let all = lists["lists"].as_array().unwrap();
    let col = &all.iter().find(|l| l["id"] == list.as_str()).unwrap()["columns"][1]["id"];
    assert!(col.is_string(), "{lists}");
    let rows = json!({"tasks":[{"list_id":list,"title":"First","request_id":"first"},{"list_id":list,"title":"Second","column_id":col,"request_id":"second"}]});
    let tasks = tool(&c, &me, "create_tasks", rows.clone()).await.unwrap();
    let first = &tasks["tasks"][0]["task_id"];
    let second = &tasks["tasks"][1]["task_id"];
    let again = tool(&c, &me, "create_tasks", rows).await.unwrap();
    assert_eq!(again["tasks"][0]["changed"], false);
    let filtered = tool(&c, &me, "list_tasks", json!({"list_id":list,"column_id":col}))
        .await
        .unwrap();
    assert_eq!(filtered["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(&filtered["tasks"][0]["id"], second);
    let steps = tool(
        &c,
        &me,
        "create_subtasks",
        json!({"task_id":first,"expected_version":1,
        "subtasks":[{"title":"Keep"},{"title":"Other","assignee_ids":[owner]}]}),
    )
    .await
    .unwrap();
    let step = &steps["task"]["subtasks"][1]["id"];
    let change = json!({"task_id":first,"expected_version":2,"subtask_id":step,"done":true});
    tool(&c, &me, "update_subtask", change.clone()).await.unwrap();
    assert!(tool(&c, &me, "update_subtask", change).await.is_err());
    let now = tool(&c, &me, "get_task", json!({"task_id":first})).await.unwrap();
    assert_eq!(now["subtasks"][0]["title"], "Keep");
    assert_eq!(now["subtasks"][1]["done"], true);
    assert_eq!(now["subtasks"][1]["assignee_ids"], json!([owner]));
    let edits = json!({"tasks":[{"task_id":first,"expected_version":3,"title":"New"},{"task_id":second,"expected_version":1,"title":"Two"}]});
    let preview = tool(&c, &me, "update_task_preview", edits.clone()).await.unwrap();
    assert_eq!(preview["changes"][0]["after"]["title"], "New");
    let apply = json!({"preview_id":preview["preview_id"],"confirmed":true});
    assert!(tool(&c, &other, "confirm_preview", apply.clone()).await.is_err());
    assert_eq!(
        tool(&c, &me, "get_task", json!({"task_id":first})).await.unwrap()["title"],
        "First"
    );
    tool(&c, &me, "complete_task", json!({"task_id":second})).await.unwrap();
    assert!(tool(&c, &me, "confirm_preview", apply).await.is_err());
    assert_eq!(
        tool(&c, &me, "get_task", json!({"task_id":first})).await.unwrap()["title"],
        "First"
    );
    let done = tool(&c, &me, "list_tasks", json!({"done_from":"today","done_to":"today"}))
        .await
        .unwrap();
    assert_eq!(&done["tasks"][0]["id"], second);
    let preview = tool(&c, &me, "update_task_preview", json!({"tasks":[edits["tasks"][0]]}))
        .await
        .unwrap();
    let apply = json!({"preview_id":preview["preview_id"],"confirmed":true});
    tool(&c, &me, "confirm_preview", apply.clone()).await.unwrap();
    // Asked again (its answer was lost), it says what was done and does nothing.
    let again = tool(&c, &me, "confirm_preview", apply).await.unwrap();
    assert_eq!(
        (&again["already"], &again["changes"][0]["after"]["title"]),
        (&json!(true), &json!("New"))
    );
    assert_eq!(
        tool(&c, &me, "get_task", json!({"task_id":first})).await.unwrap()["title"],
        "New"
    );
}

#[tokio::test]
async fn personal_planning_and_access_withdrawn_before_confirmation() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "personal@example.test").await;
    let (me, _, _) = connect(&c, &device, "Personal", json!({"write":true,"all_spaces":true})).await;
    let personal = tool(&c, &me, "list_lists", json!({})).await.unwrap();
    let space = &personal["lists"][0]["space_id"];
    let created = tool(
        &c,
        &me,
        "create_lists",
        json!({"lists":[{"name":"Groceries","space_id":space},{"name":"Home","space_id":space}]}),
    )
    .await
    .unwrap();
    let list = &created["lists"][0]["id"];
    // Asked again, also twice in one go, it makes no second board of a name.
    let again = json!({"lists":[{"name":"groceries","space_id":space},{"name":"New","space_id":space},{"name":"New","space_id":space}]});
    let again = tool(&c, &me, "create_lists", again).await.unwrap();
    assert_eq!(&again["lists"][0]["id"], list);
    assert_eq!(again["lists"][1]["id"], again["lists"][2]["id"]);
    let made: Vec<_> = again["lists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["created"] == true)
        .collect();
    assert_eq!(made, [false, true, false]);
    let tasks = tool(
        &c,
        &me,
        "create_tasks",
        json!({"tasks":[{"list_id":list,"title":"Milk"},{"list_id":list,"title":"Tea"}]}),
    )
    .await
    .unwrap();
    let id = &tasks["tasks"][0]["task_id"];
    let set = tool(
        &c,
        &me,
        "set_reminder",
        json!({"task_id":id,"at":"2035-01-02T12:00","repeat":"weekly"}),
    )
    .await
    .unwrap();
    assert_eq!(set["task"]["reminder"]["repeat"], "weekly");
    let preview = tool(
        &c,
        &me,
        "update_task_preview",
        json!({"tasks":[{"task_id":id,"expected_version":set["version"],"title":"Bread"}]}),
    )
    .await
    .unwrap();
    let path = format!("/api/v1/spaces/{}/integrations", space.as_str().unwrap());
    ok(&c, "PUT", &path, &device, json!({"policy":"read"})).await;
    let confirm = json!({"preview_id":preview["preview_id"],"confirmed":true});
    assert!(tool(&c, &me, "confirm_preview", confirm).await.is_err());
    assert_eq!(
        tool(&c, &me, "get_task", json!({"task_id":id})).await.unwrap()["title"],
        "Milk"
    );
}

// Calendars

/// A day from now, `YYYY-MM-DD`, in UTC (the tests' hub is there).
fn day(ahead: i64) -> String {
    let at = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * ahead);
    at.strftime("%Y-%m-%d").to_string()
}

fn vevent(uid: &str, body: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n{body}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
}

fn put(dav: &providers::Shared<providers::Dav>, calendar: &str, uid: &str, body: &str) {
    let mut dav = providers::held(dav);
    dav.version += 1;
    let version = dav.version;
    dav.events.insert(
        format!("/dav/me/cal/{calendar}/{uid}.ics"),
        (vevent(uid, body), version),
    );
}

async fn events(c: &Client, token: &str, from: &str, to: &str) -> Vec<Value> {
    let args = json!({"start_date": from, "end_date": to});
    let found = tool(c, token, "get_events_for_date_range", args).await.unwrap();
    found["events"].as_array().unwrap().clone()
}

fn titles(events: &[Value]) -> Vec<&str> {
    events.iter().map(|event| event["title"].as_str().unwrap()).collect()
}

async fn connect_dav(c: &Client, device: &str, address: &str) -> Value {
    let account = json!({"provider": "caldav", "address": address, "username": "me@dav.test", "password": "app-pass"});
    ok(c, "POST", "/api/v1/calendars/accounts", device, account).await
}

#[tokio::test]
async fn connected_calendars_are_read_where_the_person_is() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "cal@example.test").await;
    ok(&c, "PATCH", "/api/v1/me", &device, json!({"time_zone": "Europe/Kyiv"})).await;
    let (address, dav) = providers::dav("app-pass").await;
    let (first, second) = (day(10), day(11));
    let plain = |day: &str| day.replace('-', "");
    // Whole days; one that ends as the range starts; one over midnight; one that starts as the range ends.
    put(
        &dav,
        "work",
        "trip",
        &format!(
            "SUMMARY:Trip\r\nDTSTART;VALUE=DATE:{}\r\nDTEND;VALUE=DATE:{}",
            plain(&first),
            plain(&second)
        ),
    );
    put(
        &dav,
        "work",
        "before",
        &format!(
            "SUMMARY:Before\r\nDTSTART;TZID=Europe/Kyiv:{}T230000\r\nDTEND;TZID=Europe/Kyiv:{}T000000",
            plain(&day(9)),
            plain(&first)
        ),
    );
    put(
        &dav,
        "work",
        "night",
        &format!(
            "SUMMARY:Night\r\nDTSTART;TZID=Europe/Kyiv:{}T230000\r\nDTEND;TZID=Europe/Kyiv:{}T010000",
            plain(&day(9)),
            plain(&first)
        ),
    );
    put(
        &dav,
        "work",
        "after",
        &format!(
            "SUMMARY:After\r\nDTSTART;TZID=Europe/Kyiv:{}T000000\r\nDTEND;TZID=Europe/Kyiv:{}T010000",
            plain(&second),
            plain(&second)
        ),
    );
    put(
        &dav,
        "work",
        "call",
        &format!(
            "SUMMARY:Call\r\nDTSTART:{0}T100000Z\r\nDTEND:{0}T110000Z\r\nATTENDEE;CN=Anna:mailto:anna@private.test",
            plain(&first)
        ),
    );
    put(
        &dav,
        "seen",
        "day",
        &format!("SUMMARY:Holiday\r\nDTSTART;VALUE=DATE:{}", plain(&first)),
    );

    let wrong = json!({"provider": "caldav", "address": address, "username": "me@dav.test", "password": "no"});
    let reply = rest(&c, "POST", "/api/v1/calendars/accounts", &device, wrong).await;
    assert_eq!(
        (reply.status, &reply.json()["error"]["field"]),
        (422, &json!("password"))
    );
    let connected = connect_dav(&c, &device, &address).await;
    assert_eq!(connected["accounts"][0]["state"], "ok", "{connected}");
    assert!(!connected.to_string().contains("app-pass"));
    assert_eq!(connected["calendars"].as_array().unwrap().len(), 2);
    // The password is not in the database as it is.
    let secret: String = hub
        .db()
        .await
        .query_row("SELECT secret FROM calendar_accounts", (), |row| row.get(0))
        .await
        .unwrap();
    assert!(!secret.contains("app-pass"));
    // Signed in again, it is the same account.
    let again = connect_dav(&c, &device, &address).await;
    assert_eq!(again["accounts"].as_array().unwrap().len(), 1);

    let (me, _, id) = connect(
        &c,
        &device,
        "Calendar agent",
        json!({"write": true, "all_spaces": true}),
    )
    .await;
    let closed = tool(&c, &me, "get_connected_calendars", json!({})).await.unwrap_err();
    assert_eq!(closed["error"]["code"], "forbidden", "{closed}");
    let range = json!({"start_date": first, "end_date": first});
    assert!(tool(&c, &me, "get_events_for_date_range", range).await.is_err());
    // An integration does not open them to itself, nor sees who connected what.
    for (method, path) in [
        ("PATCH", format!("/api/v1/integrations/{id}")),
        ("POST", "/api/v1/calendars/accounts".to_string()),
        ("GET", "/api/v1/approvals".to_string()),
    ] {
        let token = ok(
            &c,
            "POST",
            "/api/v1/tokens",
            &device,
            json!({"name": method, "scopes": ["tasks:read", "tasks:write"], "all_spaces": true}),
        )
        .await;
        let token = token["token"].as_str().unwrap().to_string();
        let reply = rest(
            &c,
            method,
            &path,
            &token,
            json!({"calendar": "write", "provider": "ics", "address": "x"}),
        )
        .await;
        assert_eq!(reply.status, 403, "{path} {}", reply.text());
    }

    let path = format!("/api/v1/integrations/{id}");
    ok(&c, "PATCH", &path, &device, json!({"calendar": "read"})).await;
    let found = events(&c, &me, &first, &first).await;
    for title in ["Night", "Holiday", "Trip", "Call"] {
        assert!(titles(&found).contains(&title), "{title} {found:?}");
    }
    assert_eq!(found.len(), 4);
    let trip = found.iter().find(|event| event["title"] == "Trip").unwrap();
    assert_eq!((&trip["start"], &trip["end"]), (&json!(first), &json!(first)));
    let call = found.iter().find(|event| event["title"] == "Call").unwrap();
    let start = call["start"].as_str().unwrap();
    assert!(start.ends_with("+02:00") || start.ends_with("+03:00"), "{start}");
    assert_eq!(call["attendees"][0]["name"], "Anna");
    assert!(!call.to_string().contains("private.test"));
    let one = json!({"event_id": call["event_id"], "include_emails": true});
    let one = tool(&c, &me, "get_calendar_event", one).await.unwrap();
    assert_eq!(one["attendees"][0]["email"], "anna@private.test");
    // A page at a time.
    let args = json!({"start_date": first, "end_date": first, "limit": 3});
    let page = tool(&c, &me, "get_events_for_date_range", args).await.unwrap();
    let args = json!({"start_date": first, "end_date": first, "limit": 3, "cursor": page["next_cursor"]});
    let rest_of = tool(&c, &me, "get_events_for_date_range", args).await.unwrap();
    assert_eq!(
        (
            page["events"].as_array().unwrap().len(),
            rest_of["events"].as_array().unwrap().len()
        ),
        (3, 1)
    );
    assert_eq!(rest_of["next_cursor"], Value::Null);

    // It may only read.
    let new = json!({"events": [{"title": "X", "start": format!("{first}T09:00"), "end": format!("{first}T10:00"), "request_id": "1"}]});
    let refused = tool(&c, &me, "create_calendar_events", new).await.unwrap_err();
    assert_eq!(refused["error"]["code"], "forbidden");
    // Nothing changed: the events are not read again.
    let reports = providers::held(&dav).reports;
    let account = connected["accounts"][0]["id"].as_str().unwrap();
    ondaero_hub::calendar::sync(&hub.hub, account, false).await.unwrap();
    assert_eq!(providers::held(&dav).reports, reports);
    // What changes there comes here, and an event that stays keeps its id.
    put(
        &dav,
        "work",
        "call",
        &format!(
            "SUMMARY:Call moved\r\nDTSTART:{0}T120000Z\r\nDTEND:{0}T130000Z",
            plain(&first)
        ),
    );
    ondaero_hub::calendar::sync(&hub.hub, account, false).await.unwrap();
    let moved = tool(&c, &me, "get_calendar_event", json!({"event_id": call["event_id"]}))
        .await
        .unwrap();
    assert_eq!((&moved["title"], &moved["version"]), (&json!("Call moved"), &json!(2)));
    // A server that is away takes nothing away.
    providers::held(&dav).away = true;
    assert!(ondaero_hub::calendar::sync(&hub.hub, account, false).await.is_err());
    assert_eq!(events(&c, &me, &first, &first).await.len(), 4);
    let args = json!({"start_date": first, "end_date": first});
    let said = tool(&c, &me, "get_events_for_date_range", args).await.unwrap();
    assert_eq!(said["not_up_to_date"], json!(["Holidays", "Work"]));
    providers::held(&dav).away = false;

    // Another person, and one calendar kept from assistants, are not there.
    let (_, stranger) = person(&hub, "stranger@example.test").await;
    let (other, _, _) = connect(
        &c,
        &stranger,
        "Other",
        json!({"write": true, "all_spaces": true, "calendar": "write"}),
    )
    .await;
    assert!(events(&c, &other, &first, &first).await.is_empty());
    for (name, args) in [
        ("get_calendar_event", json!({"event_id": call["event_id"]})),
        (
            "update_calendar_events_preview",
            json!({"events": [{"event_id": call["event_id"], "expected_version": 2, "title": "Mine"}]}),
        ),
        (
            "delete_calendar_events_preview",
            json!({"events": [{"event_id": call["event_id"], "expected_version": 2}]}),
        ),
    ] {
        let error = tool(&c, &other, name, args).await.unwrap_err();
        assert_eq!(error["error"]["code"], "not_found", "{name} {error}");
    }
    let path = format!("/api/v1/calendars/accounts/{account}");
    assert_eq!(rest(&c, "DELETE", &path, &stranger, Value::Null).await.status, 404);
    let work = connected["calendars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|calendar| calendar["name"] == "Work")
        .unwrap();
    let work = format!("/api/v1/calendars/{}", work["calendar_id"].as_str().unwrap());
    assert_eq!(
        rest(&c, "PATCH", &work, &stranger, json!({"agents": "write"}))
            .await
            .status,
        404
    );
    ok(&c, "PATCH", &work, &device, json!({"agents": "off"})).await;
    assert_eq!(titles(&events(&c, &me, &first, &first).await), ["Holiday"]);
    let error = tool(&c, &me, "get_calendar_event", json!({"event_id": call["event_id"]}))
        .await
        .unwrap_err();
    assert_eq!(error["error"]["code"], "not_found");
    let path_of = format!("/api/v1/calendars/events?start_date={first}&end_date={first}");
    let own = ok(&c, "GET", &path_of, &device, Value::Null).await;
    assert_eq!(own["events"].as_array().unwrap().len(), 4);
    let taken = ok(&c, "GET", "/api/v1/me/export", &device, Value::Null).await;
    assert_eq!(taken["calendar"]["events"].as_array().unwrap().len(), 6);

    let left = ok(&c, "DELETE", &path, &device, Value::Null).await;
    assert_eq!(left["calendars"], json!([]));
    assert!(!providers::held(&dav).events.is_empty());
}

#[tokio::test]
async fn of_a_private_event_an_assistant_learns_only_the_time() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "quiet@example.test").await;
    ok(&c, "PATCH", "/api/v1/me", &device, json!({"time_zone": "Europe/Kyiv"})).await;
    let (address, dav) = providers::dav("app-pass").await;
    let on = day(10);
    let start = on.replace('-', "");
    let secret = "SUMMARY:Doctor\r\nDESCRIPTION:Secret-note\r\nLOCATION:Secret-clinic\r\n\
        ATTENDEE;CN=Secret-name:mailto:secret@private.test";
    let timed = |from: &str, to: &str| {
        format!("DTSTART;TZID=America/New_York:{start}T{from}\r\nDTEND;TZID=America/New_York:{start}T{to}")
    };
    put(
        &dav,
        "work",
        "open",
        &format!(
            "SUMMARY:Open\r\n{}",
            timed("020000", "030000").replace("America/New_York", "Europe/Berlin")
        ),
    );
    put(
        &dav,
        "work",
        "doctor",
        &format!("{secret}\r\nCLASS:PRIVATE\r\n{}", timed("040000", "050000")),
    );
    put(
        &dav,
        "work",
        "free",
        &format!(
            "{secret}\r\nCLASS:CONFIDENTIAL\r\nTRANSP:TRANSPARENT\r\n{}",
            timed("060000", "070000")
        ),
    );
    let connected = connect_dav(&c, &device, &address).await;
    let account = connected["accounts"][0]["id"].as_str().unwrap().to_string();
    let grants = json!({"write": true, "all_spaces": true, "calendar": "write"});
    let (me, _, _) = connect(&c, &device, "Curious", grants).await;
    let hides = |value: &Value| {
        let text = value.to_string();
        assert!(
            !["Doctor", "ecret", "New_York"].iter().any(|word| text.contains(word)),
            "{text}"
        );
    };

    // The person sees all of it.
    let path = format!("/api/v1/calendars/events?start_date={on}&end_date={on}");
    let own = ok(&c, "GET", &path, &device, Value::Null).await;
    let own = own["events"].as_array().unwrap();
    assert_eq!(titles(own), ["Open", "Doctor", "Doctor"]);
    assert_eq!((&own[0]["private"], &own[1]["private"]), (&json!(false), &json!(true)));
    assert_eq!(own[1]["description"], "Secret-note");

    // The assistant: the time that is taken. One that takes none is not there.
    let found = events(&c, &me, &on, &on).await;
    assert_eq!(titles(&found), ["Open", "Busy"]);
    let taken = &found[1];
    hides(taken);
    assert!(taken["start"].as_str().unwrap().contains("T1"), "{taken}");
    assert_eq!(
        (&taken["private"], &taken["busy"], &taken["can_change"]),
        (&json!(true), &json!(true), &json!(false))
    );
    let one = json!({"event_id": taken["event_id"], "include_emails": true});
    hides(&tool(&c, &me, "get_calendar_event", one).await.unwrap());
    let free = json!({"event_id": own[2]["event_id"]});
    let error = tool(&c, &me, "get_calendar_event", free).await.unwrap_err();
    assert_eq!(error["error"]["code"], "not_found");
    for word in ["doctor", "secret", "busy"] {
        let args = json!({"start_date": on, "end_date": on, "query": word});
        let answer = tool(&c, &me, "get_events_for_date_range", args).await.unwrap();
        assert_eq!(answer["events"], json!([]), "{word}");
    }
    // Over REST with a token it is the same.
    let token = json!({"name": "script", "scopes": ["tasks:read"], "all_spaces": true, "calendar": "read"});
    let token = ok(&c, "POST", "/api/v1/tokens", &device, token).await;
    let answer = ok(&c, "GET", &path, token["token"].as_str().unwrap(), Value::Null).await;
    assert_eq!(titles(answer["events"].as_array().unwrap()), ["Open", "Busy"]);
    hides(&answer);

    // It is not changed, and what refuses it does not name it.
    for (name, extra) in [
        ("update_calendar_events_preview", json!({"title": "X"})),
        ("delete_calendar_events_preview", json!({})),
    ] {
        let mut event = json!({"event_id": taken["event_id"], "expected_version": taken["version"]});
        for (key, value) in extra.as_object().unwrap() {
            event[key] = value.clone();
        }
        let error = tool(&c, &me, name, json!({"events": [event]})).await.unwrap_err();
        assert_eq!(error["error"]["code"], "forbidden", "{error}");
        hides(&error);
    }
    // A preview says that the time is taken, not by what.
    let (from, to) = (taken["start"].clone(), taken["end"].clone());
    let new = json!({"events": [{"title": "Call", "start": from, "end": to, "request_id": "call",
        "attendees": ["bob@example.test"], "send_invitations": true}]});
    let shown = tool(&c, &me, "create_calendar_events", new).await.unwrap();
    assert_eq!(shown["changes"][0]["overlaps"][0]["title"], "Busy", "{shown}");
    hides(&shown);

    // One it made itself and the person then made private: asked for again, it says no more than that.
    let mine = json!({"events": [{"title": "Plan", "start": format!("{on}T20:00"), "end": format!("{on}T21:00"), "request_id": "plan"}]});
    let made = tool(&c, &me, "create_calendar_events", mine.clone()).await.unwrap();
    assert_eq!(made["events"][0]["event"]["title"], "Plan");
    {
        let mut dav = providers::held(&dav);
        dav.version += 1;
        let version = dav.version;
        let entry = dav
            .events
            .values_mut()
            .find(|(text, _)| text.contains("SUMMARY:Plan"))
            .unwrap();
        *entry = (
            entry.0.replace("SUMMARY:Plan", "CLASS:PRIVATE\r\nSUMMARY:Doctor"),
            version,
        );
    }
    ondaero_hub::calendar::sync(&hub.hub, &account, false).await.unwrap();
    let again = tool(&c, &me, "create_calendar_events", mine).await.unwrap();
    assert_eq!(
        (&again["events"][0]["state"], &again["events"][0]["title"]),
        (&json!("exists"), &json!("Busy"))
    );
    hides(&again);
}

#[tokio::test]
async fn events_are_made_once_changed_after_a_preview_and_nobody_is_invited_unasked() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "writer@example.test").await;
    ok(&c, "PATCH", "/api/v1/me", &device, json!({"time_zone": "Europe/Kyiv"})).await;
    let (address, dav) = providers::dav("app-pass").await;
    let connected = connect_dav(&c, &device, &address).await;
    let account = connected["accounts"][0]["id"].as_str().unwrap().to_string();
    let grants = json!({"write": true, "all_spaces": true, "calendar": "write"});
    let (me, _, id) = connect(&c, &device, "Writer", grants.clone()).await;
    let (other, _, _) = connect(&c, &device, "Second", grants).await;
    let on = day(20);
    let new = json!({"events": [
        {"title": "Lunch", "start": "tomorrow 09:00", "end": "tomorrow 10:00", "request_id": "lunch", "attendees": ["Anna@Example.test"]},
        {"title": "Fair", "all_day": true, "start": on, "end": day(21), "request_id": "fair"},
    ]});
    // The answer to the first is lost on the way: asked again, there is one of each.
    providers::held(&dav).lose = true;
    assert!(tool(&c, &me, "create_calendar_events", new.clone()).await.is_err());
    let made = tool(&c, &me, "create_calendar_events", new.clone()).await.unwrap();
    assert_eq!(
        (&made["applied"], &made["complete"]),
        (&json!(true), &json!(true)),
        "{made}"
    );
    assert_eq!(
        (&made["events"][0]["state"], &made["events"][1]["state"]),
        (&json!("exists"), &json!("created"))
    );
    let again = tool(&c, &me, "create_calendar_events", new).await.unwrap();
    assert_eq!(again["events"][1]["state"], "exists");
    assert_eq!(providers::held(&dav).events.len(), 2);
    let lunch = &made["events"][0]["event"];
    let zoned = lunch["start"].as_str().unwrap();
    assert!(zoned.contains("T09:00:00+0"), "{zoned}");
    let fair = &made["events"][1]["event"];
    assert_eq!((&fair["start"], &fair["end"]), (&json!(on), &json!(day(21))));
    {
        let dav = providers::held(&dav);
        let text: String = dav.events.values().map(|(text, _)| text.replace("\r\n ", "")).collect();
        assert!(
            text.contains("SCHEDULE-AGENT=NONE") && !text.contains("RSVP=TRUE"),
            "{text}"
        );
    }
    // Invitations only after a preview that names who gets one.
    let invite = json!({"events": [{"title": "Meeting", "start": format!("{on}T12:00"), "end": format!("{on}T13:00"),
        "attendees": ["bob@example.test"], "send_invitations": true, "request_id": "meeting"}]});
    let shown = tool(&c, &me, "create_calendar_events", invite).await.unwrap();
    assert_eq!(
        (&shown["applied"], &shown["changes"][0]["invitations_to"]),
        (&json!(false), &json!(["bob@example.test"]))
    );
    assert_eq!(providers::held(&dav).events.len(), 2);
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    // It is this connection's alone.
    assert_eq!(
        tool(&c, &other, "confirm_preview", confirm.clone()).await.unwrap_err()["error"]["code"],
        "not_found"
    );
    let done = tool(&c, &me, "confirm_preview", confirm.clone()).await.unwrap();
    assert_eq!(done["events"][0]["state"], "created", "{done}");
    let puts = providers::held(&dav).puts;
    assert_eq!(
        tool(&c, &me, "confirm_preview", confirm).await.unwrap()["already"],
        true
    );
    assert_eq!(providers::held(&dav).puts, puts);
    let meeting = done["events"][0]["event"].clone();

    // This server tells the people of every change itself: it is not done as if it did not.
    let change = |extra: Value| {
        let mut event = json!({"event_id": meeting["event_id"], "expected_version": meeting["version"], "start": format!("{on}T15:00")});
        for (key, value) in extra.as_object().unwrap() {
            event[key] = value.clone();
        }
        json!({"events": [event]})
    };
    let refused = tool(&c, &me, "update_calendar_events_preview", change(json!({})))
        .await
        .unwrap_err();
    assert_eq!(refused["error"]["field"], "send_invitations");
    let busy = json!({"events": [{"title": "Busy", "start": format!("{on}T15:30"), "end": format!("{on}T16:30"), "request_id": "busy"}]});
    tool(&c, &me, "create_calendar_events", busy).await.unwrap();
    let shown = tool(
        &c,
        &me,
        "update_calendar_events_preview",
        change(json!({"send_invitations": true})),
    )
    .await
    .unwrap();
    let moved = &shown["changes"][0];
    assert!(moved["after"]["end"].as_str().unwrap().contains("T16:00"), "{moved}");
    assert_eq!(moved["overlaps"][0]["title"], "Busy");
    assert_eq!(moved["invitations_to"], json!(["b…@example.test"]));
    // Changed there meanwhile: what was shown is not applied.
    let old = change(json!({}));
    let file = {
        let dav = providers::held(&dav);
        dav.events
            .iter()
            .find(|(_, (text, _))| text.contains("Meeting"))
            .unwrap()
            .0
            .clone()
    };
    {
        let mut dav = providers::held(&dav);
        dav.version += 1;
        let version = dav.version;
        let entry = dav.events.get_mut(&file).unwrap();
        *entry = (entry.0.replace("Meeting", "Meeting (theirs)"), version);
    }
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    let error = tool(&c, &me, "confirm_preview", confirm.clone()).await.unwrap_err();
    assert_eq!(error["error"]["code"], "calendar_conflict", "{error}");
    assert_eq!(
        tool(&c, &me, "confirm_preview", confirm).await.unwrap()["state"],
        "failed"
    );
    assert!(tool(&c, &me, "update_calendar_events_preview", old).await.is_err());

    // Deleting: cancelled, then done.
    let gone = json!({"events": [{"event_id": fair["event_id"], "expected_version": fair["version"]}]});
    let shown = tool(&c, &me, "delete_calendar_events_preview", gone.clone())
        .await
        .unwrap();
    let cancelled = tool(&c, &me, "cancel_preview", json!({"preview_id": shown["preview_id"]}))
        .await
        .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    assert_eq!(
        tool(&c, &me, "confirm_preview", confirm).await.unwrap()["state"],
        "cancelled"
    );
    assert_eq!(
        titles(&events(&c, &me, &on, &on).await)
            .iter()
            .filter(|title| **title == "Fair")
            .count(),
        1
    );
    let shown = tool(&c, &me, "delete_calendar_events_preview", gone.clone())
        .await
        .unwrap();
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    tool(&c, &me, "confirm_preview", confirm).await.unwrap();
    assert!(!titles(&events(&c, &me, &on, &on).await).contains(&"Fair"));

    // One that is over, and one whose access was taken back.
    let lunch_gone = json!({"events": [{"event_id": lunch["event_id"], "expected_version": lunch["version"], "send_invitations": true}]});
    let shown = tool(&c, &me, "delete_calendar_events_preview", lunch_gone.clone())
        .await
        .unwrap();
    hub.db()
        .await
        .execute(
            "UPDATE pending_changes SET expires_ms = 1 WHERE id = ?",
            [shown["preview_id"].as_str().unwrap()],
        )
        .await
        .unwrap();
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    assert_eq!(
        tool(&c, &me, "confirm_preview", confirm).await.unwrap_err()["error"]["code"],
        "not_found"
    );
    let shown = tool(&c, &me, "delete_calendar_events_preview", lunch_gone)
        .await
        .unwrap();
    ok(
        &c,
        "PATCH",
        &format!("/api/v1/integrations/{id}"),
        &device,
        json!({"calendar": "read"}),
    )
    .await;
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    assert_eq!(
        tool(&c, &me, "confirm_preview", confirm).await.unwrap_err()["error"]["code"],
        "forbidden"
    );
    ok(
        &c,
        "PATCH",
        &format!("/api/v1/integrations/{id}"),
        &device,
        json!({"calendar": "write"}),
    )
    .await;

    // Two occurrences of one repeating event at once, and an invitation from someone else, which is not changed.
    let start = on.replace('-', "");
    put(
        &dav,
        "work",
        "daily",
        &format!(
            "SUMMARY:Daily\r\nDTSTART;TZID=Europe/Kyiv:{start}T080000\r\nDTEND;TZID=Europe/Kyiv:{start}T083000\r\nRRULE:FREQ=DAILY;COUNT=3"
        ),
    );
    put(
        &dav,
        "work",
        "theirs",
        &format!(
            "SUMMARY:Theirs\r\nORGANIZER:mailto:boss@example.test\r\nDTSTART:{start}T080000Z\r\nDTEND:{start}T090000Z"
        ),
    );
    ondaero_hub::calendar::sync(&hub.hub, &account, false).await.unwrap();
    let found = events(&c, &me, &on, &day(22)).await;
    let daily: Vec<&Value> = found.iter().filter(|event| event["title"] == "Daily").collect();
    assert_eq!(daily.len(), 3);
    let two = json!({"events": daily[..2].iter().map(|event| json!({"event_id": event["event_id"], "expected_version": event["version"], "title": "Daily!"})).collect::<Vec<_>>()});
    let shown = tool(&c, &me, "update_calendar_events_preview", two).await.unwrap();
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    let done = tool(&c, &me, "confirm_preview", confirm).await.unwrap();
    assert_eq!(done["complete"], true, "{done}");
    let found = events(&c, &me, &on, &day(22)).await;
    assert_eq!(titles(&found).iter().filter(|title| **title == "Daily!").count(), 2);
    assert_eq!(titles(&found).iter().filter(|title| **title == "Daily").count(), 1);
    let theirs = found.iter().find(|event| event["title"] == "Theirs").unwrap();
    assert_eq!(theirs["can_change"], false);
    let gone = json!({"events": [{"event_id": theirs["event_id"], "expected_version": theirs["version"]}]});
    assert_eq!(
        tool(&c, &me, "delete_calendar_events_preview", gone).await.unwrap_err()["error"]["code"],
        "forbidden"
    );
}

#[tokio::test]
async fn google_is_connected_by_the_person_who_asked_and_feeds_are_only_read() {
    let (base, google) = providers::google().await;
    common::GOOGLE.set(base).unwrap();
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "g@example.test").await;
    let (_, stranger) = person(&hub, "h@example.test").await;
    let asked = ok(
        &c,
        "POST",
        "/api/v1/calendars/accounts",
        &device,
        json!({"provider": "google"}),
    )
    .await;
    let open = url::Url::parse(asked["open"].as_str().unwrap()).unwrap();
    assert_eq!(open.host_str(), Some("accounts.google.com"));
    let pairs: std::collections::HashMap<_, _> = open.query_pairs().into_owned().collect();
    assert_eq!(pairs["code_challenge_method"], "S256");
    let back = json!({"state": pairs["state"], "code": "good"});
    let path = "/api/v1/calendars/google/finish";
    // Another person cannot take it, nor does it work twice.
    assert_eq!(rest(&c, "POST", path, &stranger, back.clone()).await.status, 422);
    let connected = ok(&c, "POST", path, &device, back.clone()).await;
    assert_eq!(connected["accounts"][0]["name"], "me@google.test");
    assert_eq!(rest(&c, "POST", path, &device, back).await.status, 422);
    let account = connected["accounts"][0]["id"].as_str().unwrap().to_string();
    let (me, _, _) = connect(
        &c,
        &device,
        "G",
        json!({"write": true, "all_spaces": true, "calendar": "write"}),
    )
    .await;
    let on = day(5);
    let new = json!({"events": [{"title": "Quiet", "start": format!("{on}T09:00"), "end": format!("{on}T10:00"),
        "time_zone": "America/New_York", "attendees": ["anna@example.test"], "request_id": "q"}]});
    let made = tool(&c, &me, "create_calendar_events", new.clone()).await.unwrap();
    assert_eq!(made["events"][0]["state"], "created", "{made}");
    assert_eq!(made["events"][0]["event"]["time_zone"], "America/New_York");
    assert_eq!(
        tool(&c, &me, "create_calendar_events", new).await.unwrap()["events"][0]["state"],
        "exists"
    );
    assert_eq!(providers::held(&google).told, ["none"]);
    let event = &made["events"][0]["event"];
    let change = json!({"events": [{"event_id": event["event_id"], "expected_version": event["version"], "title": "Loud", "send_invitations": true}]});
    let shown = tool(&c, &me, "update_calendar_events_preview", change).await.unwrap();
    assert_eq!(shown["changes"][0]["invitations_to"], json!(["a…@example.test"]));
    let confirm = json!({"preview_id": shown["preview_id"], "confirmed": true});
    let done = tool(&c, &me, "confirm_preview", confirm).await.unwrap();
    assert_eq!(done["events"][0]["event"]["title"], "Loud", "{done}");
    assert_eq!(providers::held(&google).told, ["none", "all"]);
    // Marked private there, it is only a time that is taken.
    {
        let mut google = providers::held(&google);
        google.version += 1;
        google
            .events
            .values_mut()
            .for_each(|event| event["visibility"] = json!("private"));
    }
    ondaero_hub::calendar::sync(&hub.hub, &account, false).await.unwrap();
    let hidden = events(&c, &me, &on, &on).await;
    assert_eq!((titles(&hidden), &hidden[0]["private"]), (vec!["Busy"], &json!(true)));
    // Withdrawn at Google: the person is asked to sign in again, and what was read stays.
    providers::held(&google).withdrawn = true;
    {
        // The access token it still has would work for an hour.
        let again = ok(
            &c,
            "DELETE",
            &format!("/api/v1/calendars/accounts/{account}"),
            &device,
            Value::Null,
        )
        .await;
        assert_eq!(again["accounts"], json!([]));
    }

    let (address, dav) = providers::dav("x").await;
    let start = on.replace('-', "");
    put(
        &dav,
        "work",
        "match",
        &format!("SUMMARY:Match\r\nDTSTART:{start}T180000Z\r\nDTEND:{start}T200000Z"),
    );
    let feed = json!({"provider": "ics", "address": format!("{address}/feed.ics?key=hidden")});
    let connected = ok(&c, "POST", "/api/v1/calendars/accounts", &device, feed).await;
    assert!(!connected.to_string().contains("hidden"), "{connected}");
    let found = events(&c, &me, &on, &on).await;
    assert_eq!(
        (titles(&found), &found[0]["can_change"]),
        (vec!["Match"], &json!(false))
    );
    let none = json!({"events": [{"title": "X", "start": format!("{on}T09:00"), "end": format!("{on}T10:00"), "request_id": "x"}]});
    assert!(tool(&c, &me, "create_calendar_events", none).await.is_err());
}

// The person's approval

#[tokio::test]
async fn what_needs_the_persons_approval_has_no_way_around() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "boss@example.test").await;
    let (_, stranger) = person(&hub, "nosy@example.test").await;
    let (space_id, list) = space(&c, &device, "Team").await;
    let first = task(&c, &device, &list, "First").await;
    let made = ok(
        &c,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "Agent", "scopes": ["tasks:read", "tasks:write"], "all_spaces": true}),
    )
    .await;
    let (me, id) = (
        made["token"].as_str().unwrap().to_string(),
        made["id"].as_str().unwrap().to_string(),
    );
    let path = format!("/api/v1/integrations/{id}");
    // Without it, all is as it was.
    tool(&c, &me, "complete_task", json!({"task_id": first})).await.unwrap();
    tool(&c, &me, "reopen_task", json!({"task_id": first})).await.unwrap();
    let version = tool(&c, &me, "get_task", json!({"task_id": first})).await.unwrap()["version"].clone();
    let early = json!({"tasks": [{"task_id": first, "expected_version": version, "title": "Early"}]});
    let early = tool(&c, &me, "update_task_preview", early).await.unwrap();
    ok(&c, "PATCH", &path, &device, json!({"approval": true})).await;
    assert_eq!(
        tool(&c, &me, "get_connection", json!({})).await.unwrap()["approval_needed"],
        true
    );

    // A preview from before does not slip through, nor does the assistant's own "yes".
    let confirm = json!({"preview_id": early["preview_id"], "confirmed": true});
    let waits = tool(&c, &me, "confirm_preview", confirm).await.unwrap();
    assert_eq!(
        (&waits["applied"], &waits["state"]),
        (&json!(false), &json!("waiting_for_person"))
    );
    let before = tool(&c, &me, "list_tasks", json!({"status": "all"})).await.unwrap();
    for (name, args) in [
        ("create_task", json!({"title": "New", "list_id": list})),
        ("create_tasks", json!({"tasks": [{"title": "New", "list_id": list}]})),
        (
            "update_task",
            json!({"task_id": first, "expected_version": version, "title": "Direct"}),
        ),
        (
            "update_task_preview",
            json!({"tasks": [{"task_id": first, "expected_version": version, "title": "Shown"}]}),
        ),
        ("complete_task", json!({"task_id": first})),
        ("delete_task", json!({"task_id": first})),
        ("set_reminder", json!({"task_id": first, "at": "tomorrow 09:00"})),
        ("set_task_status", json!({"task_id": first, "status": "done"})),
        ("claim_task", json!({"task_id": first})),
        ("add_comment", json!({"task_id": first, "text": "Hi"})),
        (
            "create_lists",
            json!({"lists": [{"name": "Board", "space_id": space_id}]}),
        ),
        ("create_list", json!({"name": "Board", "space_id": space_id})),
        ("update_list", json!({"list_id": list, "name": "Renamed"})),
        ("create_space", json!({"name": "Mine"})),
        ("set_personal_plan", json!({"task_id": first, "day": "today"})),
    ] {
        let kept = tool(&c, &me, name, args).await.unwrap();
        assert_eq!(kept["state"], "waiting_for_person", "{name} {kept}");
        let confirm = json!({"preview_id": kept["preview_id"], "confirmed": true});
        assert_eq!(
            tool(&c, &me, "confirm_preview", confirm).await.unwrap()["applied"],
            false
        );
    }
    assert_eq!(
        tool(&c, &me, "list_tasks", json!({"status": "all"})).await.unwrap(),
        before
    );
    for (method, path, body) in [
        (
            "POST",
            "/api/v1/tasks".to_string(),
            json!({"title": "X", "list_id": list}),
        ),
        (
            "PATCH",
            format!("/api/v1/tasks/{first}"),
            json!({"title": "X", "version": version}),
        ),
        ("DELETE", format!("/api/v1/tasks/{first}"), Value::Null),
        ("POST", format!("/api/v1/tasks/{first}/complete"), json!({})),
        ("POST", format!("/api/v1/tasks/{first}/claim"), json!({})),
        (
            "POST",
            "/api/v1/lists".to_string(),
            json!({"name": "X", "space_id": space_id}),
        ),
        ("POST", "/api/v1/spaces".to_string(), json!({"name": "X"})),
        (
            "PATCH",
            format!("/api/v1/integrations/{id}"),
            json!({"approval": false}),
        ),
        (
            "POST",
            format!("/api/v1/approvals/{}/approve", early["preview_id"].as_str().unwrap()),
            Value::Null,
        ),
    ] {
        let reply = rest(&c, method, &path, &me, body).await;
        assert_eq!(reply.status, 403, "{method} {path} {}", reply.text());
    }
    assert_eq!(
        ok(&c, "GET", "/api/v1/tasks", &me, Value::Null).await["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The same again is the one that waits.
    let twice = json!({"title": "New", "list_id": list});
    let one = tool(&c, &me, "create_task", twice.clone()).await.unwrap();
    let two = tool(&c, &me, "create_task", twice).await.unwrap();
    assert_eq!(one["preview_id"], two["preview_id"]);
    let all = ok(&c, "GET", "/api/v1/approvals", &device, Value::Null).await;
    let waiting = all["waiting"].as_array().unwrap();
    assert_eq!(waiting.len(), 16);
    assert_eq!(waiting[0]["integration"]["name"], "Agent");
    let of = |tool: &str| {
        let found = waiting.iter().find(|change| change["tool"] == tool).unwrap();
        found["id"].as_str().unwrap().to_string()
    };
    let complete = waiting.iter().find(|change| change["tool"] == "complete_task").unwrap();
    assert_eq!(
        (&complete["changes"][0]["title"], &complete["changes"][0]["list"]),
        (&json!("First"), &json!("Team board"))
    );
    // In words: no id the person could not read.
    let made = waiting.iter().find(|change| change["tool"] == "create_tasks").unwrap();
    assert_eq!(
        made["changes"],
        json!([{"tool": "create_tasks", "title": "New", "list": "Team board", "after": {}}])
    );
    // Nobody else sees or decides them.
    assert_eq!(
        ok(&c, "GET", "/api/v1/approvals", &stranger, Value::Null).await["waiting"],
        json!([])
    );
    let approve = |id: String| format!("/api/v1/approvals/{id}/approve");
    assert_eq!(
        rest(&c, "POST", &approve(of("create_task")), &stranger, Value::Null)
            .await
            .status,
        404
    );

    let done = ok(&c, "POST", &approve(of("create_task")), &device, Value::Null).await;
    assert_eq!(done["state"], "applied", "{done}");
    // Twice, it is done once.
    assert_eq!(
        ok(&c, "POST", &approve(of("create_task")), &device, Value::Null).await["state"],
        "applied"
    );
    assert_eq!(
        ok(&c, "GET", "/api/v1/tasks", &device, Value::Null).await["tasks"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let confirm = json!({"preview_id": one["preview_id"], "confirmed": true});
    let told = tool(&c, &me, "confirm_preview", confirm).await.unwrap();
    assert_eq!((&told["applied"], &told["already"]), (&json!(true), &json!(true)));
    // Rejected.
    let no = format!("/api/v1/approvals/{}/reject", of("delete_task"));
    assert_eq!(ok(&c, "POST", &no, &device, Value::Null).await["state"], "rejected");
    assert_eq!(
        ok(&c, "POST", &approve(of("delete_task")), &device, Value::Null).await["state"],
        "rejected"
    );
    // The task was edited since it was shown.
    ok(
        &c,
        "PATCH",
        &format!("/api/v1/tasks/{first}"),
        &device,
        json!({"title": "Edited", "version": version}),
    )
    .await;
    for tool in ["complete_task", "update_task_preview"] {
        let done = ok(&c, "POST", &approve(of(tool)), &device, Value::Null).await;
        assert_eq!(done["state"], "failed", "{tool} {done}");
    }
    let now = ok(&c, "GET", &format!("/api/v1/tasks/{first}"), &device, Value::Null).await;
    assert_eq!((&now["title"], &now["status"]), (&json!("Edited"), &json!("open")));
    // Cut to reading since, then disconnected: nothing it asked for happens any more.
    ok(&c, "PATCH", &path, &device, json!({"access": "read"})).await;
    let done = ok(&c, "POST", &approve(of("create_list")), &device, Value::Null).await;
    assert_eq!(done["state"], "failed");
    assert_eq!(rest(&c, "DELETE", &path, &device, Value::Null).await.status, 204);
    let done = ok(&c, "POST", &approve(of("create_lists")), &device, Value::Null).await;
    assert_eq!(done["state"], "failed");
    let lists = ok(&c, "GET", "/api/v1/lists", &device, Value::Null).await;
    assert!(!lists.to_string().contains("\"Board\""));
}

#[tokio::test]
async fn a_board_with_its_people_tags_and_a_shopping_list() {
    let hub = cloud().await;
    let c = hub.client();
    let (owner, device) = person(&hub, "owner@example.test").await;
    let (friend, theirs) = person(&hub, "friend@example.test").await;
    let (unknown, _) = person(&hub, "unknown@example.test").await;
    common::share_a_space(&mut hub.db().await, &owner, &friend).await;
    let (space_id, _) = space(&c, &device, "Home").await;
    let (me, _, _) = connect(&c, &device, "Helper", json!({"write": true, "all_spaces": true})).await;
    let args = |person: &str| json!({"name": "Trip", "space_id": space_id, "columns": [{"name": "To do"}], "members": [{"person_id": person, "role": "viewer"}]});
    // Someone the person does not know is not there, and no board is left behind.
    let error = tool(&c, &me, "create_list", args(&unknown)).await.unwrap_err();
    assert_eq!(error["error"]["code"], "not_found");
    assert!(
        !tool(&c, &me, "list_lists", json!({}))
            .await
            .unwrap()
            .to_string()
            .contains("Trip")
    );
    let made = tool(&c, &me, "create_list", args(&friend)).await.unwrap();
    assert_eq!(
        made["members"],
        json!([{"person_id": friend, "role": "viewer", "state": "invited"}])
    );
    // They see it once they accept, and only it.
    let seen = ok(&c, "GET", "/api/v1/lists", &theirs, Value::Null).await;
    assert!(!seen.to_string().contains("Trip"));
    let invites = ok(&c, "GET", "/api/v1/invites", &theirs, Value::Null).await;
    let invite = invites["invites"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{invites}"));
    ok(
        &c,
        "POST",
        &format!("/api/v1/invites/{invite}/accept"),
        &theirs,
        Value::Null,
    )
    .await;
    let seen = ok(&c, "GET", "/api/v1/lists", &theirs, Value::Null).await.to_string();
    assert!(seen.contains("Trip") && !seen.contains("Home board"));

    // Shopping: the list, what to buy on it, each thing once however often it is sent.
    let shop = json!({"lists": [{"name": "Shopping", "space_id": space_id}]});
    let shop = tool(&c, &me, "create_lists", shop).await.unwrap()["lists"][0]["id"].clone();
    let items = ["Milk", "Bread", "Coffee"]
        .map(|title| json!({"title": title, "list_id": shop, "tags": ["Food"], "request_id": format!("shop-{title}")}));
    let buy = json!({"tasks": items});
    let bought = tool(&c, &me, "create_tasks", buy.clone()).await.unwrap();
    tool(&c, &me, "create_tasks", buy).await.unwrap();
    tool(
        &c,
        &me,
        "complete_task",
        json!({"task_id": bought["tasks"][0]["task_id"]}),
    )
    .await
    .unwrap();
    let left = tool(&c, &me, "list_tasks", json!({"list_id": shop})).await.unwrap();
    assert_eq!(left["tasks"].as_array().unwrap().len(), 2);
    let tags = tool(&c, &me, "list_tags", json!({"space_id": space_id})).await.unwrap();
    assert_eq!(tags["tags"], json!([{"name": "Food", "open": 2, "done": 1}]));
    let (other, _, _) = connect(&c, &theirs, "Theirs", json!({"write": true, "all_spaces": true})).await;
    assert_eq!(
        tool(&c, &other, "list_tags", json!({})).await.unwrap()["tags"],
        json!([])
    );
    let closed = tool(&c, &other, "list_tags", json!({"space_id": space_id}))
        .await
        .unwrap_err();
    assert_eq!(closed["error"]["code"], "not_found");
}

#[tokio::test]
async fn tomorrow_at_nine_is_where_the_person_is() {
    let hub = cloud().await;
    let c = hub.client();
    let (_, device) = person(&hub, "zone@example.test").await;
    let (me, _, _) = connect(&c, &device, "Z", json!({"write": true, "all_spaces": true})).await;
    let made = tool(
        &c,
        &me,
        "create_task",
        json!({"title": "Call", "due_date": "2027-03-28"}),
    )
    .await
    .unwrap();
    let id = made["task_id"].clone();
    for (zone, hour) in [("Asia/Tokyo", 0), ("America/Phoenix", 16)] {
        ok(&c, "PATCH", "/api/v1/me", &device, json!({"time_zone": zone})).await;
        let set = json!({"task_id": id, "at": "tomorrow 09:00"});
        let set = tool(&c, &me, "set_reminder", set).await.unwrap();
        let at: jiff::Timestamp = set["task"]["reminder"]["at"].as_str().unwrap().parse().unwrap();
        assert_eq!(at.to_zoned_datetime(jiff::tz::TimeZone::UTC).hour(), hour, "{zone}");
        let today = tool(&c, &me, "list_lists", json!({})).await.unwrap()["today"].clone();
        let here = jiff::Timestamp::now().in_tz(zone).unwrap();
        assert_eq!(
            (&today["time_zone"], &today["date"]),
            (&json!(zone), &json!(here.date().to_string()))
        );
        // A date without a time is the same day everywhere.
        let task = tool(&c, &me, "get_task", json!({"task_id": id})).await.unwrap();
        assert_eq!(task["due"]["date"], "2027-03-28");
    }
    let wrong = rest(&c, "PATCH", "/api/v1/me", &device, json!({"time_zone": "Mars/Base"})).await;
    assert_eq!(wrong.status, 422);
}

const DASHBOARD: &str = "Ondaero Development Dashboard";

async fn roadmap_board() -> (TestHub, String, String) {
    roadmap_mode(false).await
}

async fn roadmap_mode(automatic: bool) -> (TestHub, String, String) {
    roadmap_fixture(automatic, false).await
}

async fn roadmap_fixture(automatic: bool, ideas: bool) -> (TestHub, String, String) {
    roadmap_with_destination(automatic, ideas, "").await
}

async fn roadmap_with_destination(automatic: bool, ideas: bool, destination: &str) -> (TestHub, String, String) {
    let mut config = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    config.roadmap = "demo-space".into();
    config.roadmap_auto = automatic;
    config.ideas_development_list = destination.to_owned();
    if ideas {
        config.ideas_space = "ideas-space".into();
        config.ideas_list = "inbox".into();
    }
    let hub = TestHub::start_cloud_with(config).await;
    let (owner, device) = person(&hub, "demo@example.test").await;
    {
        let mut db = hub.db().await;
        db.execute(
            "INSERT INTO spaces(id,name,created_ms) VALUES('demo-space',?,1)",
            [DASHBOARD],
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO space_members(space_id,user_id,role) VALUES('demo-space',?,'owner')",
            [&owner],
        )
        .await
        .unwrap();
        if ideas {
            db.execute(
                "INSERT INTO spaces(id,name,created_ms) VALUES('ideas-space','Ondaero Community Ideas',1)",
                (),
            )
            .await
            .unwrap();
            db.execute(
                "INSERT INTO space_members(space_id,user_id,role) VALUES('ideas-space',?,'owner')",
                [owner],
            )
            .await
            .unwrap();
            db.execute(
                "INSERT INTO lists(id,space_id,name,created_ms,updated_ms) VALUES('inbox','ideas-space','Inbox',1,1)",
                (),
            )
            .await
            .unwrap();
        }
    }
    let list = ok(
        &hub.client(),
        "POST",
        "/api/v1/lists",
        &device,
        json!({
            "space_id":"demo-space","name":"Demo",
            "columns":[{"name":"Backlog"},{"name":"In Progress"},{"name":"Testing"},{"name":"Done"}]
        }),
    )
    .await;
    (hub, device, list["id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn roadmap_links_approved_development_once_and_follows_the_private_task() {
    let (hub, device, _) = roadmap_with_destination(true, true, "implementation").await;
    let c = hub.client();
    let path = "/api/v1/roadmap";
    let inbox = "/api/v1/lists/inbox/roadmap-votes";
    let target = "/api/v1/lists/implementation/roadmap-votes";
    let visitor = [
        ("Content-Type".into(), "application/json".into()),
        ("X-Roadmap-Voter".into(), "a".repeat(32)),
    ];
    let send = |v: Value| Some(v.to_string().into_bytes());
    let (reader, foreign) = person(&hub, "only-ideas@example.test").await;
    {
        let mut db = hub.db().await;
        db.execute(
            "INSERT INTO space_members(space_id,user_id,role) VALUES('ideas-space',?,'editor')",
            [reader],
        )
        .await
        .unwrap();
        db.execute(
            "UPDATE lists SET columns=? WHERE id='inbox'",
            [json!([{"id":"in","name":"Inbox"},{"id":"start","name":"В разработке"},{"id":"finished","name":"Завершено"}]).to_string()],
        )
        .await
        .unwrap();
        db.execute("INSERT INTO lists(id,space_id,name,created_ms,updated_ms,columns) VALUES('implementation','demo-space','Delivery',1,1,?)",
            [json!([{"id":"todo","name":"To Do"},{"id":"build","name":"In Progress"},{"id":"test","name":"Testing"},{"id":"hold","name":"Blocked"},{"id":"end","name":"Done"}]).to_string()]).await.unwrap();
    }
    let idea = json!({"title":"SECRET submission","description":"SECRET personal information"});
    assert_eq!(
        c.send_with("POST", "/api/v1/roadmap/ideas", &visitor, send(idea))
            .await
            .status,
        202
    );
    let id: String = hub
        .db()
        .await
        .query_row("SELECT task_id FROM roadmap_ideas", (), |r| r.get(0))
        .await
        .unwrap();
    let route = format!("/api/v1/tasks/{id}");
    let manage = format!("{route}/roadmap");
    let change = |version: i64, column: &str| json!({"version":version,"column_id":column});
    let copy =
        json!({"title":"Reviewed proposal","description":"Only the approved wording","area":"cloud","platforms":[]});
    ok(&c, "PUT", &manage, &device, copy.clone()).await;
    let public = c.get(path, None).await.json()["ideas"][0]["id"].clone();
    assert_eq!(
        c.send_with(
            "POST",
            "/api/v1/roadmap/votes",
            &visitor,
            send(json!({"id":public,"choice":1}))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        rest(&c, "PATCH", &route, &foreign, change(1, "start")).await.status,
        404
    );
    assert_eq!(c.get(path, None).await.json()["ideas"][0]["status"], "approved");
    ok(&c, "PATCH", &route, &device, change(1, "start")).await;
    let links = c.get(inbox, Some(&device)).await.json();
    let linked = &links["links"][&id];
    let dev = linked["task_id"].as_str().unwrap();
    assert_eq!(linked["list_id"], "implementation");
    let dev_route = format!("/api/v1/tasks/{dev}");
    let details = c.get(&dev_route, Some(&device)).await;
    assert!(details.text().contains("Reviewed proposal") && details.text().contains("Only the approved wording"));
    assert!(!details.text().contains("SECRET"));
    assert_eq!(c.get(target, Some(&foreign)).await.status, 404);
    assert!(!c.get(inbox, Some(&foreign)).await.text().contains(dev));
    let reverse = c.get(target, Some(&device)).await.json();
    assert_eq!(reverse["links"][dev]["task_id"], id.as_str());
    assert_eq!(reverse["votes"][dev], json!({"up":1,"down":0}));
    ok(&c, "PATCH", &route, &device, change(2, "in")).await;
    ok(&c, "PATCH", &route, &device, change(3, "start")).await;
    ok(&c, "PUT", &manage, &device, copy).await;
    let count: i64 = hub
        .db()
        .await
        .query_row("SELECT COUNT(*) FROM tasks WHERE list_id='implementation'", (), |r| {
            r.get(0)
        })
        .await
        .unwrap();
    assert_eq!(count, 1);
    for (version, (col, expected)) in [
        ("build", "developing"),
        ("test", "testing"),
        ("hold", "blocked"),
        ("todo", "planned"),
        ("end", "released"),
        ("build", "developing"),
    ]
    .into_iter()
    .enumerate()
    {
        if version > 0 {
            let mut patch = change(version as i64, col);
            patch["title"] = json!("SECRET implementation details");
            ok(&c, "PATCH", &dev_route, &device, patch).await;
        }
        let page = c.send_with("GET", path, &visitor, None).await;
        assert!(!page.text().contains("SECRET") && !page.text().contains(dev));
        let page = page.json();
        assert_eq!(page["total"], 0);
        assert_eq!(page["ideas"].as_array().unwrap().len(), 1);
        let item = &page["ideas"][0];
        assert_eq!(item["id"], public);
        assert_eq!(item["status"], expected);
        let original = c.get(&route, Some(&device)).await.json();
        let original = original.get("task").unwrap_or(&original);
        assert_eq!(original["status"], if expected == "released" { "done" } else { "open" });
        assert_eq!(
            original["column_id"],
            if expected == "released" { "finished" } else { "start" }
        );
        assert_eq!(item["votes"], json!({"up":1,"down":0,"mine":1}));
        assert_eq!(
            c.get(inbox, Some(&device)).await.json()["links"][&id]["status"],
            expected
        );
    }
    ok(&c, "POST", &format!("{dev_route}/complete"), &device, Value::Null).await;
    assert_eq!(c.get(path, None).await.json()["ideas"][0]["status"], "released");
    for action in ["complete", "reopen", "complete"] {
        ok(&c, "POST", &format!("{dev_route}/{action}"), &device, Value::Null).await;
        let done = action == "complete";
        let original = c.get(&route, Some(&device)).await.json();
        let original = original.get("task").unwrap_or(&original);
        assert_eq!(original["status"], if done { "done" } else { "open" });
        assert_eq!(original["column_id"], if done { "finished" } else { "start" });
        let page = c.send_with("GET", path, &visitor, None).await.json();
        assert_eq!(page["ideas"][0]["status"], if done { "released" } else { "developing" });
        assert_eq!(page["ideas"][0]["id"], public);
        assert_eq!(page["ideas"][0]["votes"], json!({"up":1,"down":0,"mine":1}));
    }
    ok(&c, "DELETE", &manage, &device, Value::Null).await;
    let page = c.get(path, None).await.json();
    assert_eq!(page["ideas"], json!([]));
    assert_eq!(page["total"], 0);
    assert_eq!(c.get(target, Some(&device)).await.json()["votes"], json!({}));
    ok(&c, "POST", &format!("{dev_route}/reopen"), &device, Value::Null).await;
    let original = c.get(&route, Some(&device)).await.json();
    assert_eq!(original.get("task").unwrap_or(&original)["column_id"], "finished");
    assert_eq!(c.get(path, None).await.json()["ideas"], json!([]));
}

#[tokio::test]
async fn roadmap_idea_follows_its_column_without_losing_votes() {
    let (hub, device, _) = roadmap_fixture(true, true).await;
    let c = hub.client();
    let path = "/api/v1/roadmap";
    let visitor = [
        ("Content-Type".into(), "application/json".into()),
        ("X-Roadmap-Voter".into(), "a".repeat(32)),
    ];
    let other = [visitor[0].clone(), ("X-Roadmap-Voter".into(), "b".repeat(32))];
    let send = |v: Value| Some(v.to_string().into_bytes());
    let cols = json!([{"id":"in","name":"Входящие"},{"id":"dev","name":"В разработке"},
        {"id":"qa","name":"Тестирование"},{"id":"end","name":"Завершено"},{"id":"secret","name":"SECRET"}]);
    hub.db()
        .await
        .execute("UPDATE lists SET columns=? WHERE id='inbox'", [cols.to_string()])
        .await
        .unwrap();
    let idea = json!({"title":"Private request","description":"SECRET private note"});
    assert_eq!(
        c.send_with("POST", "/api/v1/roadmap/ideas", &visitor, send(idea))
            .await
            .status,
        202
    );
    let id: String = hub
        .db()
        .await
        .query_row("SELECT task_id FROM roadmap_ideas", (), |r| r.get(0))
        .await
        .unwrap();
    let route = format!("/api/v1/tasks/{id}");
    let manage = format!("{route}/roadmap");
    let stats = "/api/v1/lists/inbox/roadmap-votes";
    let stages = c.get(stats, Some(&device)).await.json()["idea_stages"].clone();
    assert_eq!(
        stages,
        json!({"in":"approved","dev":"developing","qa":"testing","end":"released","secret":"approved"})
    );
    let change = |version: i64, column: &str| json!({"version":version,"column_id":column});
    ok(&c, "PATCH", &route, &device, change(1, "dev")).await;
    assert_eq!(c.get(path, None).await.json()["ideas"], json!([]));
    ok(&c, "PATCH", &route, &device, change(2, "in")).await;
    let copy = json!({"title":"Public idea","description":"Approved text","area":"cloud","platforms":[]});
    ok(&c, "PUT", &manage, &device, copy).await;
    let initial = c.get(path, None).await.json()["ideas"][0].clone();
    assert_eq!(initial["status"], "approved");
    for (headers, choice) in [(&visitor, 1), (&other, -1)] {
        assert_eq!(
            c.send_with(
                "POST",
                "/api/v1/roadmap/votes",
                headers,
                send(json!({"id":initial["id"],"choice":choice}))
            )
            .await
            .status,
            200
        );
    }
    for (i, (column, status)) in [
        ("dev", "developing"),
        ("qa", "testing"),
        ("end", "released"),
        ("secret", "approved"),
        ("dev", "developing"),
    ]
    .into_iter()
    .enumerate()
    {
        ok(&c, "PATCH", &route, &device, change(i as i64 + 3, column)).await;
        for (headers, choice) in [(&visitor, 1), (&other, -1)] {
            let page = c.send_with("GET", path, headers, None).await.json();
            assert_eq!(page["total"], 0);
            assert_eq!(page["ideas"].as_array().unwrap().len(), 1);
            let card = &page["ideas"][0];
            assert_eq!(card["id"], initial["id"]);
            assert_eq!(card["status"], status);
            assert_eq!(card["votes"], json!({"up":1,"down":1,"mine":choice}));
            assert!(!card.to_string().contains("SECRET"));
        }
    }
    ok(&c, "POST", &format!("{route}/complete"), &device, Value::Null).await;
    let completed = c.send_with("GET", path, &visitor, None).await.json();
    assert_eq!(completed["ideas"][0]["status"], "released");
    assert_eq!(completed["ideas"][0]["id"], initial["id"]);
    assert_eq!(completed["ideas"][0]["votes"], json!({"up":1,"down":1,"mine":1}));
    assert_eq!(
        c.get(stats, Some(&device)).await.json()["votes"][&id],
        json!({"up":1,"down":1})
    );
}

#[tokio::test]
async fn roadmap_community_moderation_and_votes() {
    let (hub, device, list) = roadmap_fixture(true, true).await;
    let c = hub.client();
    let path = "/api/v1/roadmap";
    let post = "/api/v1/roadmap/ideas";
    let votes = "/api/v1/roadmap/votes";
    let dev = task(&c, &device, &list, "SECRET development").await;
    let visitor = [
        ("Content-Type".into(), "application/json".into()),
        ("X-Roadmap-Voter".into(), "a".repeat(32)),
    ];
    let other = [visitor[0].clone(), ("X-Roadmap-Voter".into(), "b".repeat(32))];
    let send = |v: Value| Some(v.to_string().into_bytes());
    let idea = json!({"title":"SECRET private submission","description":"SECRET unreviewed text"});
    let mut attack = idea.clone();
    attack["list_id"] = json!(list);
    assert_eq!(c.send_with("POST", post, &visitor, send(attack)).await.status, 422);
    for _ in 0..2 {
        let response = c.send_with("POST", post, &visitor, send(idea.clone())).await;
        assert_eq!(response.status, 202, "{}", response.text());
        assert_eq!(response.json(), json!({"queued":true}));
    }
    let rows = hub
        .db()
        .await
        .query_map(
            "SELECT id,note FROM tasks WHERE list_id='inbox' AND space_id='ideas-space'",
            (),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let (id, note) = &rows[0];
    assert_eq!(note, "SECRET unreviewed text");
    let manage = format!("/api/v1/tasks/{id}/roadmap");
    let before = c.get(path, None).await;
    assert!(!before.text().contains("SECRET"));
    assert_eq!(before.json()["ideas"], json!([]));
    assert_eq!(before.json()["total"], 1);
    assert_eq!(
        c.send_with("POST", votes, &visitor, send(json!({"id":id,"choice":1})))
            .await
            .status,
        404
    );
    let copy = json!({"title":"Public idea","description":"Reviewed text","area":"cloud","platforms":[]});
    let (reader, foreign) = person(&hub, "other@example.test").await;
    let stats = "/api/v1/lists/inbox/roadmap-votes";
    let dev_stats = format!("/api/v1/lists/{list}/roadmap-votes");
    assert_eq!(c.get(stats, None).await.status, 401);
    assert_eq!(c.get(stats, Some(&foreign)).await.status, 404);
    assert_eq!(c.get(&dev_stats, Some(&foreign)).await.status, 404);
    hub.db()
        .await
        .execute(
            "INSERT INTO space_members(space_id,user_id,role) VALUES('ideas-space',?,'viewer')",
            [&reader],
        )
        .await
        .unwrap();
    let hidden = json!({"community":true,"idea_stages":{}, "votes":{(id):null}});
    assert_eq!(c.get(stats, Some(&foreign)).await.json(), hidden);
    assert_eq!(c.get(&dev_stats, Some(&foreign)).await.status, 404);
    assert_eq!(c.get(stats, Some(&device)).await.json(), hidden);
    assert_eq!(rest(&c, "PUT", &manage, &foreign, copy.clone()).await.status, 404);
    assert_eq!(
        rest(
            &c,
            "PUT",
            &format!("/api/v1/tasks/{dev}/roadmap"),
            &device,
            copy.clone()
        )
        .await
        .status,
        404
    );
    let ordinary = task(&c, &device, "inbox", "SECRET internal").await;
    assert_eq!(
        rest(
            &c,
            "PUT",
            &format!("/api/v1/tasks/{ordinary}/roadmap"),
            &device,
            copy.clone()
        )
        .await
        .status,
        404
    );
    assert_eq!(c.get(&manage, Some(&device)).await.json()["idea"], true);
    ok(&c, "PUT", &manage, &device, copy).await;
    assert_eq!(
        c.get(stats, Some(&device)).await.json(),
        json!({"community":true,"idea_stages":{},"votes":{(id):{"up":0,"down":0}}})
    );
    let approved = c.get(path, None).await;
    assert!(!approved.text().contains("SECRET"));
    assert!(!approved.text().contains(id));
    let data = approved.json();
    assert_eq!(data["ideas"][0]["description"], "Reviewed text");
    assert_eq!(data["total"], 1);
    for target in [&data["ideas"][0]["id"], &data["cards"][0]["id"]] {
        let vote = |v: i64| send(json!({"id":target,"choice":v}));
        assert_eq!(c.send_with("POST", votes, &visitor, vote(3)).await.status, 422);
        for _ in 0..2 {
            let up = c.send_with("POST", votes, &visitor, vote(1)).await;
            assert_eq!(up.json(), json!({"up":1,"down":0,"mine":1}));
        }
        assert_eq!(c.send_with("POST", votes, &other, vote(1)).await.json()["up"], 2);
        let (endpoint, task_id) = if target == &data["ideas"][0]["id"] {
            (stats, id)
        } else {
            (dev_stats.as_str(), &dev)
        };
        assert_eq!(
            c.get(endpoint, Some(&device)).await.json()["votes"][task_id],
            json!({"up":2,"down":0})
        );
        assert_eq!(
            c.send_with("POST", votes, &visitor, vote(-1)).await.json(),
            json!({"up":1,"down":1,"mine":-1})
        );
        assert_eq!(
            c.send_with("POST", votes, &other, vote(0)).await.json(),
            json!({"up":0,"down":1,"mine":0})
        );
    }
    assert_eq!(
        c.get(stats, Some(&device)).await.json(),
        json!({"community":true,"idea_stages":{},"votes":{(id):{"up":0,"down":1}}})
    );
    assert_eq!(
        c.get(stats, Some(&foreign)).await.json(),
        c.get(stats, Some(&device)).await.json()
    );
    assert_eq!(c.get(path, None).await.json()["ideas"][0]["votes"]["mine"], 0);
    assert_eq!(
        c.send_with("GET", path, &visitor, None).await.json()["cards"][0]["votes"]["mine"],
        -1
    );
    ok(&c, "DELETE", &manage, &device, Value::Null).await;
    assert_eq!(c.get(path, None).await.json()["ideas"], json!([]));
    assert_eq!(
        c.send_with(
            "POST",
            votes,
            &visitor,
            send(json!({"id":data["ideas"][0]["id"],"choice":1}))
        )
        .await
        .status,
        404
    );
    assert_eq!(c.get(stats, Some(&device)).await.json(), hidden);
    db_move_idea(&hub, &list, id).await;
    assert_eq!(
        c.get(&dev_stats, Some(&device)).await.json(),
        json!({"community":false,"votes":{(dev):{"up":0,"down":1}}})
    );
    assert_eq!(c.get(path, None).await.json()["total"], 1);
    hub.db()
        .await
        .execute("UPDATE spaces SET name='Renamed' WHERE id='ideas-space'", ())
        .await
        .unwrap();
    assert_eq!(c.send_with("POST", post, &visitor, send(idea)).await.status, 404);
}

async fn db_move_idea(hub: &TestHub, list: &str, id: &str) {
    hub.db()
        .await
        .execute(
            "UPDATE tasks SET list_id=?,space_id='demo-space' WHERE id=?",
            [list, id],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn roadmap_automatic_projects_only_the_pinned_space() {
    let (hub, device, list) = roadmap_mode(true).await;
    let c = hub.client();
    let path = "/api/v1/roadmap";
    let id = task(&c, &device, &list, "SECRET Bluetooth Windows person@example.test").await;
    let (_, other) = space(&c, &device, DASHBOARD).await;
    let hidden = task(&c, &device, &other, "SECRET outside").await;
    let manage = format!("/api/v1/tasks/{id}/roadmap");
    assert_eq!(c.get(&manage, Some(&device)).await.status, 404);
    assert_eq!(
        rest(&c, "PUT", &manage, &device, json!({"title":"SECRET"}))
            .await
            .status,
        404
    );
    let initial = c.get(path, None).await;
    assert_eq!(initial.json()["total"], 1);
    let card = initial.json()["cards"][0].clone();
    assert_eq!(card["title"], "Bluetooth connectivity");
    assert_eq!(card["title_ru"], "Подключение по Bluetooth");
    assert_eq!(card["updated_ms"].as_i64().unwrap() % 86_400_000, 0);
    assert_eq!(card["platforms"], json!(["Windows"]));
    assert_eq!(card.as_object().unwrap().len(), 9);
    assert!(card["description"].as_str().unwrap().contains("wireless devices"));
    assert!(
        card["description_ru"]
            .as_str()
            .unwrap()
            .contains("беспроводные устройства")
    );
    for private in [&id, &hidden, &list, "demo-space", "SECRET", "example.test", "Demo"] {
        assert!(!initial.text().contains(private));
    }
    let second = task(&c, &device, &list, "SECRET unknown").await;
    ok(
        &c,
        "POST",
        &format!("/api/v1/tasks/{id}/status"),
        &device,
        json!({"status":"in_progress"}),
    )
    .await;
    let all = c.get(path, None).await.json();
    assert_eq!(all["total"], 2);
    assert_eq!(all["counts"]["planned"], 1);
    let planned = c.get("/api/v1/roadmap?stage=planned", None).await.json();
    assert_eq!(planned["total"], 1);
    assert_eq!(planned["counts"]["developing"], 1);
    assert_eq!(planned["cards"][0]["title"], "Product improvements");
    assert_ne!(planned["cards"][0]["id"], card["id"]);
    let filtered = c
        .get("/api/v1/roadmap?stage=developing&area=devices&platform=Windows", None)
        .await
        .json();
    assert_eq!(filtered["cards"][0]["id"], card["id"]);
    assert_eq!(c.get("/api/v1/roadmap?stage=secret", None).await.status, 422);
    assert_eq!(c.get("/api/v1/roadmap?space_id=other", None).await.status, 422);
    let route = format!("/api/v1/tasks/{id}");
    let current = c.get(&route, Some(&device)).await.json();
    let version = current["version"]
        .as_i64()
        .or_else(|| current["task"]["version"].as_i64())
        .unwrap();
    ok(&c, "PATCH", &route, &device, json!({"version":version,"list_id":other})).await;
    assert_eq!(c.get(path, None).await.json()["total"], 1);
    hub.db()
        .await
        .execute("UPDATE spaces SET name=? WHERE id='demo-space'", ["renamed"])
        .await
        .unwrap();
    assert_eq!(c.get(path, None).await.json()["total"], 0);
    hub.db()
        .await
        .execute("UPDATE spaces SET name=? WHERE id='demo-space'", [DASHBOARD])
        .await
        .unwrap();
    ok(&c, "DELETE", &format!("/api/v1/tasks/{second}"), &device, Value::Null).await;
    assert_eq!(c.get(path, None).await.json()["total"], 0);
}

#[tokio::test]
async fn roadmap_titles_distinguish_meanings_before_filters_and_pagination() {
    let (hub, device, list) = roadmap_mode(true).await;
    let c = hub.client();
    let path = "/api/v1/roadmap";
    for private in [
        "SECRET TWS сведения о батарее",
        "SECRET Уведомления о низком заряде",
        "SECRET Проверка поддержки гарнитур",
        "SECRET Устройства проверки Razer",
        "SECRET Устройства проверки Logitech",
        "SECRET Bluetooth Linux",
        "SECRET Bluetooth Android",
        "SECRET one @example.test",
        "SECRET two @example.test",
        "SECRET Bluetooth Linux исправить",
    ] {
        task(&c, &device, &list, private).await;
    }
    hub.db()
        .await
        .execute("UPDATE tasks SET note=? WHERE list_id=?", ["PRIVATE_NOTE", &list])
        .await
        .unwrap();
    let response = c.get(path, None).await;
    assert!(!response.text().contains("PRIVATE_NOTE"));
    assert!(!response.text().contains("SECRET"));
    assert!(!response.text().contains("example.test"));
    let all = response.json();
    let cards = all["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 10);
    let earbuds = cards
        .iter()
        .find(|v| v["title_ru"] == "Заряд левого и правого наушника по отдельности")
        .unwrap();
    assert_eq!(
        earbuds["description_ru"],
        "Помочь заметить, если один наушник разряжается быстрее другого."
    );
    for card in cards {
        for key in ["description", "description_ru"] {
            assert!(!card[key].as_str().unwrap().is_empty());
        }
    }
    for key in ["title", "title_ru"] {
        let labels: std::collections::HashSet<_> = cards.iter().map(|v| v[key].as_str().unwrap()).collect();
        assert_eq!(labels.len(), cards.len());
        assert!(labels.iter().all(|v| v.chars().count() <= 90));
    }
    for expected in [
        "Заряд левого и правого наушника по отдельности",
        "Предупреждение о разряде батареи",
        "Определение гарнитур с микрофоном",
        "Проверка совместимости устройств Razer",
        "Проверка совместимости устройств Logitech",
        "Подключение по Bluetooth · Linux",
        "Подключение по Bluetooth · Linux · Исправления",
        "Подключение по Bluetooth · Android",
    ] {
        assert!(cards.iter().any(|v| v["title_ru"] == expected), "{expected}");
    }
    let android = c.get("/api/v1/roadmap?platform=Android&limit=1", None).await.json();
    assert_eq!(android["cards"][0]["title"], "Bluetooth connectivity · Android");
    for (i, card) in cards.iter().enumerate() {
        let page = c.get(&format!("{path}?offset={i}&limit=1"), None).await.json();
        assert_eq!(&page["cards"][0], card);
    }
}

#[tokio::test]
async fn roadmap_is_opt_in_owner_only_and_revocable() {
    let path = "/api/v1/roadmap";
    let off = cloud().await;
    assert_eq!(off.client().get(path, None).await.status, 404);
    let (hub, device, list) = roadmap_board().await;
    let c = hub.client();
    let id = task(&c, &device, &list, "SECRET title").await;
    let second = task(&c, &device, &list, "SECRET draft").await;
    let manage = format!("/api/v1/tasks/{id}/roadmap");
    let data = json!({"title":"Public","description":"Preview","platforms":["Web"],"area":"workspace"});
    let (_, other) = space(&c, &device, DASHBOARD).await;
    let hidden = task(&c, &device, &other, "SECRET other").await;
    let outside = format!("/api/v1/tasks/{hidden}/roadmap");
    assert_eq!(rest(&c, "PUT", &outside, &device, data.clone()).await.status, 404);
    let (editor, token) = person(&hub, "editor@example.test").await;
    hub.db()
        .await
        .execute(
            "INSERT INTO space_members(space_id,user_id,role) VALUES('demo-space',?,'editor')",
            [editor],
        )
        .await
        .unwrap();
    assert_eq!(rest(&c, "PUT", &manage, &token, data.clone()).await.status, 404);
    let key = ok(
        &c,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name":"key","scopes":["tasks:read","tasks:write"]}),
    )
    .await;
    assert_eq!(
        rest(&c, "PUT", &manage, key["token"].as_str().unwrap(), data.clone())
            .await
            .status,
        403
    );
    assert_eq!(c.get(&manage, None).await.status, 401);
    assert_eq!(
        rest(&c, "PUT", &manage, &device, json!({"note":"SECRET"})).await.status,
        422
    );
    assert_eq!(c.get(path, None).await.json()["total"], 0);
    ok(&c, "PUT", &manage, &device, data.clone()).await;
    let visible = c.get(path, None).await;
    assert_eq!(visible.headers["cache-control"], "no-store");
    assert_eq!(visible.json()["total"], 1);
    assert_eq!(visible.json()["cards"][0]["title"], "Public");
    for secret in [
        &id,
        &second,
        &list,
        &hidden,
        "SECRET",
        "demo-space",
        "note",
        "assignee",
        "column_id",
    ] {
        assert!(!visible.text().contains(secret));
    }
    assert_eq!(c.get("/api/v1/roadmap?platform=Linux", None).await.json()["total"], 0);
    assert_eq!(c.get("/api/v1/roadmap?space_id=demo-space", None).await.status, 422);
    let status = format!("/api/v1/tasks/{id}/status");
    for (internal, external) in [
        ("in_progress", "developing"),
        ("testing", "testing"),
        ("done", "released"),
    ] {
        ok(&c, "POST", &status, &device, json!({"status":internal})).await;
        assert_eq!(c.get(path, None).await.json()["cards"][0]["status"], external);
    }
    let other_card = format!("/api/v1/tasks/{second}/roadmap");
    ok(&c, "PUT", &other_card, &device, data.clone()).await;
    let page = c.get("/api/v1/roadmap?limit=1&area=workspace", None).await.json();
    assert_eq!(page["next"], 1);
    assert_eq!(page["completed_7d"], 1);
    assert_eq!(page["completed_30d"], 1);
    let tag = c.get(path, None).await.headers["etag"].to_str().unwrap().to_owned();
    let headers = [("If-None-Match".into(), tag)];
    assert_eq!(c.send_with("GET", path, &headers, None).await.status, 304);
    assert_eq!(rest(&c, "DELETE", &manage, &token, Value::Null).await.status, 404);
    ok(&c, "DELETE", &manage, &device, Value::Null).await;
    let fresh = c.send_with("GET", path, &headers, None).await;
    assert_eq!(fresh.status, 200);
    assert_eq!(fresh.json()["completed_30d"], 0);
    assert_eq!(fresh.json()["total"], 1);
    // Approval cannot follow a move, even a round trip to an identically named space.
    let route = format!("/api/v1/tasks/{second}");
    for destination in [&other, &list] {
        let current = c.get(&route, Some(&device)).await.json();
        let version = current["version"]
            .as_i64()
            .or_else(|| current["task"]["version"].as_i64())
            .unwrap();
        ok(
            &c,
            "PATCH",
            &route,
            &device,
            json!({"version":version,"list_id": destination}),
        )
        .await;
        assert_eq!(c.get(path, None).await.json()["total"], 0);
    }
    ok(&c, "PUT", &other_card, &device, data).await;
    ok(&c, "DELETE", &route, &device, Value::Null).await;
    assert_eq!(c.get(path, None).await.json()["total"], 0);
}

#[tokio::test]
#[ignore = "manual local demo only, temporary database on loopback"]
async fn roadmap_demo() {
    let (hub, device, list) = roadmap_board().await;
    let c = hub.client();
    let examples = [
        (
            "todo",
            "Календарь команды",
            "Сравнивайте планы нескольких досок в одном календаре.",
            vec!["Web", "Windows"],
            "workspace",
        ),
        (
            "in_progress",
            "Передача файлов рядом",
            "Выберите устройство и отправьте файл прямо с рабочего стола.",
            vec!["Linux", "Android"],
            "devices",
        ),
        (
            "testing",
            "Таймер на острове",
            "Следите за временем до перерыва, не сворачивая рабочее окно.",
            vec!["Windows"],
            "island",
        ),
        (
            "done",
            "Фильтры на досках",
            "Оставьте на доске задачи нужного участника или выберите несколько меток.",
            vec!["Web", "Android"],
            "workspace",
        ),
        (
            "todo",
            "Напоминания без сети",
            "Получайте уведомления о задачах даже в режиме полёта.",
            vec!["Android"],
            "devices",
        ),
        (
            "done",
            "Общие списки",
            "Приглашайте коллег в список по электронной почте.",
            vec!["Web", "Hub"],
            "cloud",
        ),
        (
            "in_progress",
            "Подключение календаря",
            "Добавляйте встречи из рабочего календаря в план дня.",
            vec!["Hub", "Web"],
            "integrations",
        ),
    ];
    for (status, title, description, platforms, area) in examples {
        let id = task(&c, &device, &list, &format!("Private demo: {title}")).await;
        if status != "todo" {
            ok(
                &c,
                "POST",
                &format!("/api/v1/tasks/{id}/status"),
                &device,
                json!({"status":status}),
            )
            .await;
        }
        ok(
            &c,
            "PUT",
            &format!("/api/v1/tasks/{id}/roadmap"),
            &device,
            json!({ "title":title,"description":description,"platforms":platforms,"area":area}),
        )
        .await;
    }
    println!("Temporary demo Hub http://127.0.0.1:{}", hub.api_port);
    tokio::time::sleep(std::time::Duration::from_secs(4 * 3600)).await;
}

#[tokio::test]
async fn a_key_notifies_only_its_persons_devices_and_only_when_allowed() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, device) = person(&hub, "a@example.test").await;
    let (_, other) = person(&hub, "b@example.test").await;
    let (home, board) = space(&client, &device, "Production").await;
    let (_, hidden) = space(&client, &device, "Hidden").await;
    let (_, foreign) = space(&client, &other, "Foreign").await;
    let made = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "Deploy", "scopes": ["tasks:read"], "spaces": [{"space_id": home, "list_id": board, "access": "read"}]}),
    )
    .await;
    assert_eq!(made["grants"]["notify"], false);
    let (id, key) = (made["id"].as_str().unwrap(), made["token"].as_str().unwrap());
    let (mut mine, _) = client.connect_ws(&device).await;
    let (mut theirs, _) = client.connect_ws(&other).await;
    let path = "/api/v1/notifications";
    let note = json!({"title": " Build is ready ", "text": "v1.2", "list_id": board});

    // Not until the person allows it, and a key cannot allow itself.
    let refused = rest(&client, "POST", path, key, note.clone()).await;
    assert_eq!(
        (refused.status, refused.json()["error"]["code"].clone()),
        (403, json!("forbidden"))
    );
    let manage = format!("/api/v1/integrations/{id}");
    assert_eq!(
        rest(&client, "PATCH", &manage, key, json!({"notify": true}))
            .await
            .status,
        403
    );
    let listed = ok(&client, "PATCH", &manage, &device, json!({"notify": true})).await;
    assert_eq!(listed["integrations"][0]["notify"], true);
    assert_eq!(listed["integrations"][0]["spaces"][0]["list_id"], json!(board));

    assert_eq!(
        ok(&client, "POST", path, key, note.clone()).await,
        json!({"delivered": 1, "people": 1})
    );
    let told = mine.next_of("event").await;
    assert_eq!((&told["from"], &told["kind"]), (&json!("hub"), &json!("note")));
    assert_eq!(told["data"]["app"], "Deploy · Production board");
    assert_eq!(told["data"]["title"], "Build is ready");
    assert_eq!(told["data"]["text"], "v1.2");
    let heard = theirs.drain(200).await;
    assert!(heard.iter().all(|message| message["t"] != "event"), "{heard:?}");

    // A board it was not given answers as one that does not exist.
    let answer = |list: &str| rest(&client, "POST", path, key, json!({"title": "x", "list_id": list}));
    let missing = answer("nothing").await;
    assert_eq!(missing.status, 404);
    for list in [&hidden, &foreign] {
        let refused = answer(list).await;
        assert_eq!((refused.status, refused.text()), (404, missing.text()));
    }
    for wrong in [json!({}), json!({"title": "  "}), json!({"title": "x", "app": "Bank"})] {
        assert_eq!(rest(&client, "POST", path, key, wrong).await.status, 422);
    }
    assert!(mine.drain(200).await.iter().all(|message| message["t"] != "event"));

    // What it did is written down, without what it said.
    let log = ok(&client, "GET", &format!("{manage}/log"), &device, Value::Null).await;
    assert_eq!(log["entries"][0]["action"], "notified");
    assert_eq!(log["entries"][0]["list_name"], "Production board");
    assert!(!log.to_string().contains("Build is ready"));

    // One gone wrong is slowed down; taken back, it stops at once.
    let mut last = 0;
    for _ in 0..31 {
        last = rest(&client, "POST", path, key, json!({"title": "again"})).await.status;
        if last == 429 {
            break;
        }
    }
    assert_eq!(last, 429);
    ok(&client, "PATCH", &manage, &device, json!({"notify": false})).await;
    let made = ok(
        &client,
        "POST",
        "/api/v1/tokens",
        &device,
        json!({"name": "Second", "notify": true}),
    )
    .await;
    let second = made["token"].as_str().unwrap();
    assert_eq!(
        rest(&client, "POST", path, second, json!({"title": "x"})).await.status,
        200
    );
    let again = format!("/api/v1/integrations/{}", made["id"].as_str().unwrap());
    ok(&client, "PATCH", &again, &device, json!({"notify": false})).await;
    assert_eq!(
        rest(&client, "POST", path, second, json!({"title": "x"})).await.status,
        403
    );
}

#[tokio::test]
async fn a_key_notifies_the_people_its_owner_chose_from_a_space_or_a_board() {
    let hub = cloud().await;
    let client = hub.client();
    let (_, boss) = person(&hub, "boss@example.test").await;
    let (anna, annas) = person(&hub, "anna@example.test").await;
    let (oleg, olegs) = person(&hub, "oleg@example.test").await;
    let (guest, guests) = person(&hub, "guest@example.test").await;
    let (stranger, _) = person(&hub, "stranger@example.test").await;
    let (home, board) = space(&client, &boss, "Company").await;
    let (_, other) = space(&client, &boss, "Other").await;
    let second = ok(
        &client,
        "POST",
        "/api/v1/lists",
        &boss,
        json!({"name": "Billing", "space_id": home}),
    )
    .await;
    let billing = second["list_id"]
        .as_str()
        .or(second["id"].as_str())
        .unwrap()
        .to_string();
    let sql = async |query: &str, args: &[&str]| {
        hub.hub
            .db()
            .await
            .unwrap()
            .execute(
                query,
                args.iter()
                    .map(|arg| ondaero_hub::db::Val::Text(Some(arg.to_string())))
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
    };
    let join = "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'editor')";
    sql(join, &[&home, &anna]).await;
    sql(join, &[&home, &oleg]).await;
    sql(
        "INSERT INTO board_access (id, list_id, user_id, invited_by, role, expires_ms, accepted) \
         SELECT 'invite', ?, ?, user_id, 'viewer', 0, 1 FROM space_members WHERE role = 'owner' AND space_id = ?",
        &[&billing, &guest, &home],
    )
    .await;

    // Anna for everything in the space, Oleg and the guest for one board. The boss's own devices stay out of it.
    let whole = json!({"space_id": home, "person_id": anna});
    let people = json!([
        whole,
        {"space_id": home, "list_id": billing, "person_id": oleg},
        {"space_id": home, "list_id": billing, "person_id": guest},
    ]);
    let body = json!({"name": "Mail", "notify_people": people});
    let made = ok(&client, "POST", "/api/v1/tokens", &boss, body).await;
    let (id, key) = (made["id"].as_str().unwrap(), made["token"].as_str().unwrap());
    let manage = format!("/api/v1/integrations/{id}");
    let listed = ok(&client, "GET", "/api/v1/integrations", &boss, Value::Null).await;
    assert_eq!(listed["notify_people"], true);
    assert_eq!(listed["integrations"][0]["notify_people"].as_array().unwrap().len(), 3);
    let (mut boss_hears, _) = client.connect_ws(&boss).await;
    let (mut anna_hears, _) = client.connect_ws(&annas).await;
    let (mut oleg_hears, _) = client.connect_ws(&olegs).await;
    let (mut guest_hears, _) = client.connect_ws(&guests).await;
    let path = "/api/v1/notifications";
    let send = async |list: Option<&str>| {
        let note = json!({"title": "New letter", "list_id": list});
        ok(&client, "POST", path, key, note).await
    };

    assert_eq!(send(None).await, json!({"delivered": 3, "people": 3}));
    let told = anna_hears.next_of("event").await;
    assert_eq!(told["data"]["title"], "New letter");
    assert!(told["data"]["app"].as_str().unwrap().starts_with("Mail · "));
    oleg_hears.next_of("event").await;
    guest_hears.next_of("event").await;
    // A board of the space: whoever was chosen for it, and for the whole space. The key was not given the board.
    assert_eq!(send(Some(&billing)).await["people"], 3);
    assert_eq!(anna_hears.next_of("event").await["data"]["app"], "Mail · Billing");
    assert_eq!(send(Some(&board)).await, json!({"delivered": 1, "people": 1}));
    anna_hears.next_of("event").await;
    assert!(
        boss_hears
            .drain(200)
            .await
            .iter()
            .all(|message| message["t"] != "event")
    );
    let log = ok(&client, "GET", &format!("{manage}/log"), &boss, Value::Null).await;
    let sent = |index: usize| log["entries"][index]["people"].as_array().unwrap().len();
    assert_eq!((sent(0), sent(1), sent(2)), (1, 3, 3), "{log}");
    // A board nobody was chosen for is not there for the key.
    let hidden = json!({"title": "x", "list_id": other});
    assert_eq!(rest(&client, "POST", path, key, hidden).await.status, 404);

    // Some of them only: the key learns whom it may name, and anyone else it names is left out.
    let found = ok(&client, "GET", "/api/v1/notifications/people", key, Value::Null).await;
    let names: Vec<&str> = found["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["person_id"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 3, "{found}");
    assert!([&anna, &oleg, &guest].iter().all(|one| names.contains(&one.as_str())));
    let some = |ids: Value| json!({"title": "For Oleg", "person_ids": ids});
    let sent = ok(&client, "POST", path, key, some(json!([oleg, stranger]))).await;
    assert_eq!(sent, json!({"delivered": 1, "people": 1}));
    oleg_hears.next_of("event").await; // the one about the board, from before
    assert_eq!(oleg_hears.next_of("event").await["data"]["title"], "For Oleg");
    assert!(
        anna_hears
            .drain(200)
            .await
            .iter()
            .all(|message| message["t"] != "event")
    );
    let nobody = ok(&client, "POST", path, key, some(json!([]))).await;
    assert_eq!(nobody, json!({"delivered": 0, "people": 0}));
    assert_eq!(rest(&client, "POST", path, key, some(json!("all"))).await.status, 422);
    let plain = ok(&client, "POST", "/api/v1/tokens", &boss, json!({"name": "Plain"})).await;
    let plain = plain["token"].as_str().unwrap();
    let found = ok(&client, "GET", "/api/v1/notifications/people", plain, Value::Null).await;
    assert_eq!(found, json!({"people": []}));

    // Only the owner chooses, only among those who see the place, and never through a key.
    let choose = |token: &str, manage: &str, people: Value| {
        let (token, manage) = (token.to_string(), manage.to_string());
        let client = &client;
        async move {
            rest(client, "PATCH", &manage, &token, json!({"notify_people": people}))
                .await
                .status
        }
    };
    for (wrong, status) in [
        (json!([{"space_id": home, "person_id": stranger}]), 404),
        (json!([{"space_id": home, "person_id": guest}]), 404),
        (json!([{"space_id": home, "list_id": board, "person_id": guest}]), 404),
        (json!([{"space_id": home, "list_id": other, "person_id": anna}]), 404),
        (json!([{"space_id": "nothing", "person_id": anna}]), 404),
        (json!("everyone"), 422),
    ] {
        assert_eq!(choose(&boss, &manage, wrong.clone()).await, status, "{wrong}");
    }
    assert_eq!(choose(key, &manage, json!([])).await, 403);
    let hers = ok(&client, "POST", "/api/v1/tokens", &annas, json!({"name": "Hers"})).await;
    let hers = format!("/api/v1/integrations/{}", hers["id"].as_str().unwrap());
    let to_oleg = json!([{"space_id": home, "person_id": oleg}]);
    assert_eq!(choose(&annas, &hers, to_oleg).await, 403);

    // Each of them sees where it comes from and may turn it off; the owner cannot turn it back on by saving again.
    let sources = "/api/v1/notifications/sources";
    let found = ok(&client, "GET", sources, &annas, Value::Null).await;
    assert_eq!(
        (&found["sources"][0]["name"], &found["sources"][0]["muted"]),
        (&json!("Mail"), &json!(false))
    );
    assert_eq!(
        found["sources"][0]["from"][0],
        json!({"space_name": "Company", "list_name": null})
    );
    let mine = format!("{sources}/{id}");
    assert_eq!(
        rest(&client, "PATCH", &mine, &boss, json!({"muted": true}))
            .await
            .status,
        404
    );
    ok(&client, "PATCH", &mine, &annas, json!({"muted": true})).await;
    ok(&client, "PATCH", &manage, &boss, json!({"notify_people": people})).await;
    assert_eq!(send(None).await["people"], 2);
    ok(&client, "PATCH", &mine, &annas, json!({"muted": false})).await;
    assert_eq!(send(None).await["people"], 3);

    // Whoever leaves the space hears nothing more, and nor does anyone once its owner closes it to integrations.
    sql(
        "DELETE FROM space_members WHERE space_id = ? AND user_id = ?",
        &[&home, &anna],
    )
    .await;
    assert_eq!(send(None).await["people"], 2);
    let policy = format!("/api/v1/spaces/{home}/integrations");
    ok(&client, "PUT", &policy, &boss, json!({"policy": "off"})).await;
    assert_eq!(send(None).await, json!({"delivered": 0, "people": 0}));
    ok(&client, "PUT", &policy, &boss, json!({"policy": "write"})).await;
    // One who no longer owns the space tells its people nothing.
    sql(
        "UPDATE space_members SET role = 'editor' WHERE space_id = ? AND role = 'owner'",
        &[&home],
    )
    .await;
    assert_eq!(send(None).await["people"], 0);
    ok(&client, "PATCH", &manage, &boss, json!({"notify_people": []})).await;
    assert_eq!(
        rest(&client, "POST", path, key, json!({"title": "x"})).await.status,
        403
    );
}
