// Copyright 2023 Jeremy Wall
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
    Json, Router,
};

use maud::{html, Markup};
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use crate::dashboard::{
    log_query_data, graph_query_data, AxisDefinition, Dashboard, Graph, SpanConfig, Orientation, LogStream,
};
use crate::query::{self, MetricsQueryResult, LogQueryResult};

type Config = State<Arc<Vec<Dashboard>>>;

#[derive(Serialize, Deserialize)]
pub enum QueryPayload {
    Metrics(GraphPayload),
    Logs(LogsPayload),
}

#[derive(Serialize, Deserialize)]
pub struct GraphPayload {
    pub legend_orientation: Option<Orientation>,
    pub yaxes: Vec<AxisDefinition>,
    pub plots: Vec<MetricsQueryResult>,
}

#[derive(Serialize, Deserialize)]
pub struct LogsPayload {
    pub lines: LogQueryResult,
}

pub async fn loki_query(
    State(config): Config,
    Path((dash_idx, loki_idx)): Path<(usize, usize)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<QueryPayload>, StatusCode> {
    let dash = config
        .get(dash_idx)
        .ok_or(StatusCode::NOT_FOUND)?;
    let log = dash
        .logs
        .as_ref()
        .and_then(|logs| logs.get(loki_idx))
        .ok_or(StatusCode::NOT_FOUND)?;
    let lines = log_query_data(log, dash, query_to_span_config(&query))
        .await
        .map_err(|e| {
            error!(err=?e, "Log query failed");
            StatusCode::BAD_GATEWAY
        })?;
    Ok(Json(QueryPayload::Logs(LogsPayload {
        lines,
    })))
}

pub async fn graph_query(
    State(config): Config,
    Path((dash_idx, graph_idx)): Path<(usize, usize)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<QueryPayload>, StatusCode> {
    debug!("Getting data for query");
    let dash = config
        .get(dash_idx)
        .ok_or(StatusCode::NOT_FOUND)?;
    let graph = dash
        .graphs
        .as_ref()
        .and_then(|graphs| graphs.get(graph_idx))
        .ok_or(StatusCode::NOT_FOUND)?;
    let filters = query_to_filterset(&query);
    let plots = graph_query_data(graph, dash, query_to_span_config(&query), &filters)
        .await
        .map_err(|e| {
            error!(err=?e, "Graph query failed");
            StatusCode::BAD_GATEWAY
        })?;
    Ok(Json(QueryPayload::Metrics(GraphPayload {
        legend_orientation: graph.legend_orientation.clone(),
        yaxes: graph.yaxes.clone(),
        plots,
    })))
}

fn query_to_filterset<'v, 'a: 'v>(query: &'a HashMap<String, String>) -> Option<HashMap<&'v str, &'v str>> {
    debug!(query_params=?query, "Filtering query params to filter requests");
    let mut label_set = HashMap::new();
    for (k, v) in query.iter() {
        if k.starts_with("filter-") {
            if let Some(label) = k.strip_prefix("filter-") {
                label_set.insert(label, v.as_str());
            }
        }
    }
    if label_set.is_empty() {
        None
    } else {
        Some(label_set)
    }
}

fn query_to_span_config<'a>(query: &'a HashMap<String, String>) -> Option<SpanConfig> {
    let query_span = {
        if query.contains_key("end")
            && query.contains_key("duration")
            && query.contains_key("step_duration")
        {
            Some(SpanConfig {
                end: query["end"].clone(),
                duration: query["duration"].clone(),
                step_duration: query["step_duration"].clone(),
            })
        } else {
            None
        }
    };
    query_span
}

pub fn mk_api_routes(config: Arc<Vec<Dashboard>>) -> Router<Config> {
    // Query routes
    Router::new()
        .route(
            "/dash/:dash_idx/graph/:graph_idx",
            get(graph_query).with_state(config.clone()),
        )
        .route(
            "/dash/:dash_idx/log/:log_idx",
            get(loki_query).with_state(config),
        )
}

pub fn log_component(dash_idx: usize, log_idx: usize, log: &LogStream) -> Markup {
    let log_id = format!("log-{}-{}", dash_idx, log_idx);
    let log_data_uri = format!("/api/dash/{}/log/{}", dash_idx, log_idx);
    let log_embed_uri = format!("/embed/dash/{}/log/{}", dash_idx, log_idx);
    html! {
        div class="graph-card" {
            div class="graph-card-header" {
                h2 class="graph-card-title" { (log.title) }
                a href=(log_embed_uri) class="graph-card-embed" { "embed" }
            }
            div class="graph-card-body" style="padding: 0;" {
                log-viewer uri=(log_data_uri) id=(log_id) { }
            }
        }
    }
}

pub fn graph_component(dash_idx: usize, graph_idx: usize, graph: &Graph) -> Markup {
    let graph_id = format!("graph-{}-{}", dash_idx, graph_idx);
    let graph_data_uri = format!("/api/dash/{}/graph/{}", dash_idx, graph_idx);
    let graph_embed_uri = format!("/embed/dash/{}/graph/{}", dash_idx, graph_idx);
    let allow_filters = graph.plots.iter().find(|p| p.query.contains(query::FILTER_PLACEHOLDER)).is_some();
    html!(
        div class="graph-card" {
            div class="graph-card-header" {
                h2 class="graph-card-title" { (graph.title) }
                a href=(graph_embed_uri) class="graph-card-embed" { "embed" }
            }
            div class="graph-card-body" {
                @if graph.d3_tick_format.is_some() {
                    graph-plot allow-uri-filters=(allow_filters) uri=(graph_data_uri) id=(graph_id) d3-tick-format=(graph.d3_tick_format.as_ref().unwrap()) { }
                } @else {
                    graph-plot allow-uri-filters=(allow_filters) uri=(graph_data_uri) id=(graph_id) { }
                }
            }
        }
    )
}

pub async fn graph_ui(
    State(config): State<Config>,
    Path((dash_idx, graph_idx)): Path<(usize, usize)>,
) -> Result<Markup, StatusCode> {
    let graph = config
        .get(dash_idx)
        .and_then(|d| d.graphs.as_ref())
        .and_then(|graphs| graphs.get(graph_idx))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(graph_component(dash_idx, graph_idx, graph))
}

pub async fn log_ui(
    State(config): State<Config>,
    Path((dash_idx, log_idx)): Path<(usize, usize)>,
) -> Result<Markup, StatusCode> {
    let log = config
        .get(dash_idx)
        .and_then(|d| d.logs.as_ref())
        .and_then(|logs| logs.get(log_idx))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(log_component(dash_idx, log_idx, log))
}

pub async fn dash_ui(State(config): State<Config>, Path(dash_idx): Path<usize>) -> Result<Markup, StatusCode> {
    dash_elements(config, dash_idx)
}

fn dash_elements(config: State<Arc<Vec<Dashboard>>>, dash_idx: usize) -> Result<maud::PreEscaped<String>, StatusCode> {
    let dash = config
        .get(dash_idx)
        .ok_or(StatusCode::NOT_FOUND)?;
    let graph_components = if let Some(graphs) = dash
        .graphs
        .as_ref() {
        let graph_iter = graphs.iter()
        .enumerate()
        .collect::<Vec<(usize, &Graph)>>();
        Some(html! {
            @for (idx, graph) in &graph_iter {
                (graph_component(dash_idx, *idx, *graph))
            }
        })
    } else {
        None
    };
    let log_components = if let Some(logs) = dash.logs.as_ref() {
        let log_iter = logs.iter().enumerate().collect::<Vec<(usize, &LogStream)>>();
        Some(html! {
            @for (idx, log) in &log_iter {
                (log_component(dash_idx, *idx, *log))
            }
        })
    } else {
        None
    };
    Ok(html!(
        div class="dashboard-header" {
            h1 class="dashboard-title" { (dash.title) }
            span-selector {}
        }
        @if graph_components.is_some() { (graph_components.unwrap()) }
        @if log_components.is_some() { (log_components.unwrap()) }
    ))
}

pub fn mk_ui_routes(config: Arc<Vec<Dashboard>>) -> Router<Config> {
    Router::new()
        .route(
            "/dash/:dash_idx",
            get(dash_ui).with_state(State(config.clone())),
        )
        .route(
            "/dash/:dash_idx/graph/:graph_idx",
            get(graph_ui).with_state(State(config)),
        )
}

fn graph_lib_prelude() -> Markup {
    html! {
        script src="/js/plotly.js" { }
        script type="module" defer src="/js/lib.mjs" {  }
        link rel="stylesheet" href="/static/site.css" {  }
    }
}

pub async fn graph_embed(
    State(config): State<Config>,
    Path((dash_idx, graph_idx)): Path<(usize, usize)>,
) -> Result<Markup, StatusCode> {
    let content = graph_ui(State(config.clone()), Path((dash_idx, graph_idx))).await?;
    Ok(html! {
        html {
            head {
                title { ("Heracles - Prometheus Unshackled") }
            }
            body {
                (graph_lib_prelude())
                (content)
            }
        }
    })
}

pub async fn log_embed(
    State(config): State<Config>,
    Path((dash_idx, log_idx)): Path<(usize, usize)>,
) -> Result<Markup, StatusCode> {
    let content = log_ui(State(config.clone()), Path((dash_idx, log_idx))).await?;
    Ok(html! {
        html {
            head {
                title { ("Heracles - Prometheus Unshackled") }
            }
            body {
                (graph_lib_prelude())
                (content)
            }
        }
    })
}

async fn index_html(config: Config, dash_idx: Option<usize>) -> Markup {
    html! {
        html {
            head {
                title { ("Heracles - Prometheus Unshackled") }
            }
            body {
                script src="/js/htmx.js" {  }
                (graph_lib_prelude())
                (app(State(config.clone()), dash_idx).await)
            }
        }
    }
}

pub async fn index(State(config): State<Config>) -> Markup {
    index_html(config, None).await
}

pub async fn dashboard_direct(State(config): State<Config>, Path(dash_idx): Path<usize>) -> Markup {
    index_html(config, Some(dash_idx)).await
}

fn render_index(config: State<Arc<Vec<Dashboard>>>, dash_idx: Option<usize>) -> Markup {
    let titles = config
        .iter()
        .map(|d| d.title.clone())
        .enumerate()
        .collect::<Vec<(usize, String)>>();
    html! {
        div class="app-layout" {
            nav class="sidebar" {
                div class="sidebar-header" { "Heracles" }
                ul class="sidebar-nav" {
                    @for title in &titles {
                        li class=(if dash_idx == Some(title.0) { "sidebar-nav-item active" } else { "sidebar-nav-item" })
                           hx-push-url=(format!("/dash/{}", title.0))
                           hx-get=(format!("/ui/dash/{}", title.0))
                           hx-target="#dashboard" { (title.1) }
                    }
                }
            }
            div class="main-content" id="dashboard" {
                @if let Some(dash_idx) = dash_idx {
                    @if let Ok(content) = dash_elements(config, dash_idx) {
                        (content)
                    } @else {
                        p { "Dashboard not found." }
                    }
                }
            }
        }
    }
}

pub async fn app(State(config): State<Config>, dash_idx: Option<usize>) -> Markup {
    render_index(config, dash_idx)
}

fn static_response(content: &str, content_type: &str, max_age: u32) -> Response<String> {
    Response::builder()
        .header("Content-Type", content_type)
        .header("Cache-Control", format!("public, max-age={}", max_age))
        .body(content.to_string())
        .expect("Invalid static response")
}

pub async fn htmx() -> Response<String> {
    // Vendored library — cache for 7 days
    static_response(include_str!("../static/htmx.min.js"), "text/javascript", 604800)
}

pub async fn plotly() -> Response<String> {
    // Vendored library — cache for 7 days
    static_response(include_str!("../static/plotly-2.27.0.min.js"), "text/javascript", 604800)
}

pub async fn lib() -> Response<String> {
    // App code — cache for 5 minutes
    static_response(include_str!("../static/lib.mjs"), "text/javascript", 300)
}

pub fn mk_js_routes(config: Arc<Vec<Dashboard>>) -> Router<Config> {
    Router::new()
        .route("/plotly.js", get(plotly))
        .route("/lib.mjs", get(lib))
        .route("/htmx.js", get(htmx))
        .with_state(State(config))
}

pub fn mk_static_routes(config: Arc<Vec<Dashboard>>) -> Router<Config> {
    Router::new()
        .route(
            "/site.css",
            get(|| async {
                // App styles — cache for 5 minutes
                static_response(include_str!("../static/site.css"), "text/css", 300)
            }),
        )
        .with_state(State(config))
}
