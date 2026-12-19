// SPDX-License-Identifier: GPL-3.0-or-later
//! A cloud hub's outside integrations: signing MCP clients in with OAuth, what each may see and change, and several of
//! them at work on one board.

mod common;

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
    assert!(tool(&c, &me, "confirm_preview", apply).await.is_err());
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

const DASHBOARD: &str = "Ondaero Development Dashboard";

async fn roadmap_board() -> (TestHub, String, String) {
    roadmap_mode(false).await
}

async fn roadmap_mode(automatic: bool) -> (TestHub, String, String) {
    let mut config = ondaero_hub::config::Cloud::new(common::CLOUD_URL);
    config.roadmap = "demo-space".into();
    config.roadmap_auto = automatic;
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
            [owner],
        )
        .await
        .unwrap();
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
    assert_eq!(card.as_object().unwrap().len(), 7);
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
