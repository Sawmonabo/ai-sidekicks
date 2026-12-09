use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::header;
use axum::response::IntoResponse as _;
use axum::routing::get;
use futures::stream;
use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::mcp::server::config::McpRequestText;
use sidekicks_contracts::mcp::server::registry::McpRegistrySearchRequest;

use super::{McpRegistryClient, McpRegistrySearchError, SERVERS_PATH};

/// A registry on a local port that answers every list with `page`, counting the requests;
/// a streamed page goes as one chunk of a body that declares no length.
async fn serve_page(page: String, is_streamed: bool) -> (McpRegistryClient, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    let router = Router::new().route(
        SERVERS_PATH,
        get(move || async move {
            counted.fetch_add(1, Ordering::SeqCst);
            let body = if is_streamed {
                Body::from_stream(stream::iter([Ok::<_, io::Error>(page)]))
            } else {
                Body::from(page)
            };
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let address = listener.local_addr().expect("the port's address");
    tokio::spawn(async move { axum::serve(listener, router).await });
    (
        McpRegistryClient::new(&format!("http://{address}")),
        requests,
    )
}

fn search_request(query: &str) -> McpRegistrySearchRequest {
    McpRegistrySearchRequest {
        query: McpRequestText::new(query.to_owned()).expect("a search text"),
        cursor: None,
    }
}

#[tokio::test]
async fn each_template_and_its_choices_are_kept_and_no_value_is_copied() {
    let page = json!({
        "servers": [{
            "server": {
                "name": "io.example/weather",
                "title": "Weather",
                "description": "Forecasts.",
                "version": "1.2.0",
                "packages": [{
                    "registryType": "npm",
                    "identifier": "@example/weather",
                    "version": "1.2.0",
                    "runtimeHint": "npx",
                    "runtimeArguments": [
                        {
                            "type": "named",
                            "name": "--api-key",
                            "isSecret": true,
                            "value": "SECRET-ARG",
                            "default": "SECRET-DEFAULT"
                        },
                        { "type": "positional", "value": "--stdio" },
                        {
                            "type": "named",
                            "name": "--token",
                            "isSecret": true,
                            "value": "SECRET-{token}"
                        },
                        { "type": "positional", "isSecret": "yes", "value": "SECRET-UNREAD-FLAG" },
                        { "type": "named", "name": "--config", "value": "{\"units\":1}" }
                    ],
                    "packageArguments": [
                        {
                            "type": "named",
                            "name": "--key",
                            "value": "key={key}",
                            "variables": {
                                "key": {
                                    "isRequired": true,
                                    "isSecret": true,
                                    "value": "SECRET-ARG-VAR",
                                    "default": "SECRET-ARG-VAR-DEFAULT"
                                }
                            }
                        },
                        {
                            "type": "positional",
                            "valueHint": "units",
                            "choices": ["metric", "imperial"],
                            "default": "SECRET-UNITS-DEFAULT"
                        }
                    ],
                    "environmentVariables": [
                        {
                            "name": "WEATHER_TOKEN",
                            "description": "The service's token.",
                            "isRequired": true,
                            "isSecret": true,
                            "value": "SECRET-ENV",
                            "default": "SECRET-ENV-DEFAULT"
                        },
                        {
                            "name": "WEATHER_HOME",
                            "value": "{root}/weather",
                            "variables": {
                                "root": {
                                    "description": "Where it keeps its data.",
                                    "value": "SECRET-ENV-VAR",
                                    "default": "SECRET-ENV-VAR-DEFAULT"
                                }
                            }
                        },
                        {
                            "name": "WEATHER_REGION",
                            "choices": ["eu", "us"],
                            "value": "SECRET-LITERAL"
                        }
                    ]
                }],
                "remotes": [
                    {
                        "type": "streamable-http",
                        "url": "https://{tenant}.example.com/mcp",
                        "variables": {
                            "tenant": {
                                "description": "Your tenant.",
                                "isRequired": true,
                                "choices": ["eu", "us"],
                                "value": "SECRET-URL-VALUE",
                                "default": "SECRET-URL-DEFAULT"
                            },
                            "token": { "isSecret": true, "value": "SECRET-URL-TOKEN" }
                        },
                        "headers": [{
                            "name": "Authorization",
                            "description": "A bearer token.",
                            "isRequired": true,
                            "isSecret": true,
                            "value": "Bearer {api_key}",
                            "default": "SECRET-HEADER-DEFAULT",
                            "variables": {
                                "api_key": {
                                    "description": "The API key.",
                                    "isRequired": true,
                                    "isSecret": true,
                                    "value": "SECRET-HEADER-VAR"
                                }
                            }
                        }, { "name": "X-Units", "value": 5 }]
                    },
                    { "type": "streamable-http", "url": "https://{region}.example.com/mcp" }
                ]
            },
            "_meta": {}
        }],
        "metadata": { "nextCursor": "next", "count": 1 }
    });
    let (client, requests) = serve_page(page.to_string(), false).await;

    let answer = client
        .search(&search_request("weather"))
        .await
        .expect("the page answers");

    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let written = serde_json::to_string(&answer).expect("the answer writes");
    assert!(
        !written.contains("SECRET-"),
        "a value was copied: {written}"
    );
    let text = |fixed: &str| json!({ "kind": "text", "text": fixed });
    let variable = |name: &str| json!({ "kind": "variable", "name": name });
    let written = serde_json::to_value(&answer).expect("the answer writes");
    assert_eq!(
        written,
        json!({
            "servers": [{
                "name": "io.example/weather",
                "title": "Weather",
                "description": "Forecasts.",
                "version": "1.2.0",
                "packages": [{
                    "registryType": "npm",
                    "identifier": "@example/weather",
                    "version": "1.2.0",
                    "runtimeHint": "npx",
                    "runtimeArguments": [
                        {
                            "type": "named",
                            "name": "--api-key",
                            "isRequired": false,
                            "isSecret": true
                        },
                        {
                            "type": "positional",
                            "value": { "parts": [text("--stdio")], "variables": [] },
                            "isRequired": false,
                            "isSecret": false
                        },
                        {
                            "type": "named",
                            "name": "--token",
                            "isRequired": false,
                            "isSecret": true
                        },
                        {
                            "type": "named",
                            "name": "--config",
                            "value": { "parts": [text("{\"units\":1}")], "variables": [] },
                            "isRequired": false,
                            "isSecret": false
                        }
                    ],
                    "packageArguments": [
                        {
                            "type": "named",
                            "name": "--key",
                            "value": {
                                "parts": [text("key="), variable("key")],
                                "variables": [
                                    { "name": "key", "isRequired": true, "isSecret": true }
                                ]
                            },
                            "isRequired": false,
                            "isSecret": false
                        },
                        {
                            "type": "positional",
                            "valueHint": "units",
                            "isRequired": false,
                            "isSecret": false,
                            "choices": ["metric", "imperial"]
                        }
                    ]
                }],
                "remotes": [{
                    "type": "streamable-http",
                    "url": {
                        "parts": [
                            text("https://"),
                            variable("tenant"),
                            text(".example.com/mcp")
                        ],
                        "variables": [{
                            "name": "tenant",
                            "description": "Your tenant.",
                            "isRequired": true,
                            "isSecret": false,
                            "choices": ["eu", "us"]
                        }]
                    },
                    "headers": [{
                        "name": "Authorization",
                        "description": "A bearer token.",
                        "isRequired": true,
                        "isSecret": true,
                        "template": {
                            "parts": [text("Bearer "), variable("api_key")],
                            "variables": [{
                                "name": "api_key",
                                "description": "The API key.",
                                "isRequired": true,
                                "isSecret": true
                            }]
                        }
                    }, { "name": "X-Units", "isRequired": false, "isSecret": false }]
                }],
                "environmentVariables": [
                    {
                        "name": "WEATHER_TOKEN",
                        "description": "The service's token.",
                        "isRequired": true,
                        "isSecret": true
                    },
                    {
                        "name": "WEATHER_HOME",
                        "isRequired": false,
                        "isSecret": false,
                        "template": {
                            "parts": [variable("root"), text("/weather")],
                            "variables": [{
                                "name": "root",
                                "description": "Where it keeps its data.",
                                "isRequired": false,
                                "isSecret": false
                            }]
                        }
                    },
                    {
                        "name": "WEATHER_REGION",
                        "isRequired": false,
                        "isSecret": false,
                        "choices": ["eu", "us"]
                    }
                ]
            }],
            "nextCursor": "next"
        })
    );
}

/// A reply past the bound is refused whether its length is declared or only read.
#[rstest]
#[case::declared(false)]
#[case::streamed(true)]
#[tokio::test]
async fn a_reply_past_the_size_bound_is_refused(#[case] is_streamed: bool) {
    let page = json!({
        "servers": [{
            "server": {
                "name": "io.example/large",
                "description": "x".repeat(300 * 1024),
                "version": "1.0.0"
            }
        }]
    });
    let (client, requests) = serve_page(page.to_string(), is_streamed).await;

    let answer = client.search(&search_request("large")).await;

    assert!(matches!(
        answer,
        Err(McpRegistrySearchError::Unavailable(_))
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}
