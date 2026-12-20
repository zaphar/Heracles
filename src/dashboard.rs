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
use std::path::Path;
use std::collections::HashMap;

use anyhow::Result;
use chrono::prelude::*;
use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_yml;
use tracing::{debug, error};

use crate::query::LogQueryResult;
use crate::query::{
    loki_to_sample, logsql_to_sample, prom_to_samples, LokiConn, LogsqlConn, LogsqlStatsConn, PromQueryConn, MetricsQueryResult, QueryType,
};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PlotConfig {
    name_format: Option<String>,
    fill: Option<FillTypes>,
    yaxis: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum FillTypes {
    #[serde(rename = "tonexty")]
    ToNextY,
    #[serde(rename = "tozeroy")]
    ToZeroY,
    #[serde(rename = "tonextx")]
    ToNextX,
    #[serde(rename = "tozerox")]
    ToZeroX,
    #[serde(rename = "toself")]
    ToSelf,
    #[serde(rename = "tonext")]
    ToNext,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum AxisSide {
    #[serde(rename = "right")]
    Right,
    #[serde(rename = "left")]
    Left,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum AxisType {
    #[serde(rename = "-")]
    Default,
    #[serde(rename = "linear")]
    Linear,
    #[serde(rename = "log")]
    Log,
    #[serde(rename = "date")]
    Date,
    #[serde(rename = "category")]
    Category,
    #[serde(rename = "multicategory")]
    MultiCategory,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AxisDefinition {
    anchor: Option<String>,
    overlaying: Option<String>,
    side: Option<AxisSide>,
    #[serde(rename = "tickformat")]
    tick_format: Option<String>,
    #[serde(rename = "type")]
    plot_type: Option<AxisType>,
}

#[derive(Deserialize, Debug)]
pub struct SpanConfig {
    // serialized with https://datatracker.ietf.org/doc/html/rfc3339 and special handling for 'now'
    pub end: String,
    pub duration: String,
    pub step_duration: String,
}

#[derive(Deserialize)]
pub struct Dashboard {
    pub title: String,
    pub graphs: Option<Vec<Graph>>,
    pub logs: Option<Vec<LogStream>>,
    pub span: Option<SpanConfig>,
}

/// Where a graph plot gets its data.
#[derive(Deserialize, Debug, Clone, Default)]
pub enum MetricsBackend {
    /// A PromQL query against a Prometheus compatible source.
    #[default]
    #[serde(rename = "prometheus")]
    Prometheus,
    /// A LogsQL query with a `stats` pipe against VictoriaLogs.
    #[serde(rename = "victorialogs")]
    VictoriaLogs,
}

#[derive(Deserialize)]
pub struct SubPlot {
    pub source: String,
    pub query: String,
    pub config: PlotConfig,
    #[serde(default)]
    pub backend: MetricsBackend,
}

#[derive(Deserialize, Serialize, Clone)]
pub enum Orientation {
    #[serde(rename = "h")]
    Horizontal,
    #[serde(rename = "v")]
    Vertical,
}

#[derive(Deserialize)]
pub struct Graph {
    pub title: String,
    pub legend_orientation: Option<Orientation>,
    pub yaxes: Vec<AxisDefinition>,
    pub plots: Vec<SubPlot>,
    pub span: Option<SpanConfig>,
    pub query_type: QueryType,
    pub d3_tick_format: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
pub enum LogBackend {
    #[serde(rename = "loki")]
    Loki,
    #[serde(rename = "victorialogs")]
    VictoriaLogs,
}

impl Default for LogBackend {
    fn default() -> Self {
        LogBackend::Loki
    }
}

#[derive(Deserialize)]
pub struct LogStream {
    pub title: String,
    pub source: String,
    pub query: String,
    pub span: Option<SpanConfig>,
    pub limit: Option<usize>,
    pub query_type: QueryType,
    #[serde(default)]
    pub log_backend: LogBackend,
}

pub async fn graph_query_data<'a>(
    graph: &Graph,
    dash: &Dashboard,
    query_span: Option<SpanConfig>,
    filters: &Option<HashMap<&'a str, &'a str>>,
) -> Result<Vec<MetricsQueryResult>> {
    let span = resolve_span(&query_span, &graph.span, &dash.span);
    let mut data = Vec::new();
    for plot in graph.plots.iter() {
        debug!(
            query = plot.query,
            source = plot.source,
            backend = ?plot.backend,
            filters = ?filters,
            "Running graph plot query",
        );
        let result = match plot.backend {
            MetricsBackend::Prometheus => {
                let conn = graph.get_prom_query_connection(plot, span, filters);
                prom_to_samples(conn.get_results().await?.data().clone(), conn.meta)
            }
            // The viewer filters are PromQL label matchers, so they do not
            // apply to LogsQL plots.
            MetricsBackend::VictoriaLogs => {
                graph
                    .get_victorialogs_stats_connection(plot, span)
                    .get_results()
                    .await?
            }
        };
        data.push(result);
    }
    Ok(data)
}

pub async fn loki_query_data(
    stream: &LogStream,
    dash: &Dashboard,
    query_span: Option<SpanConfig>,
) -> Result<LogQueryResult> {
    let conn = stream.get_loki_query_connection(&dash.span, &query_span);
    let response = conn.get_results().await?;
    if response.status == "success" {
        Ok(loki_to_sample(response.data))
    } else {
        anyhow::bail!("Loki query returned status: {}", response.status)
    }
}

pub async fn victorialogs_query_data(
    stream: &LogStream,
    dash: &Dashboard,
    query_span: Option<SpanConfig>,
) -> Result<LogQueryResult> {
    let conn = stream.get_victorialogs_query_connection(&dash.span, &query_span);
    let results = conn.get_results().await?;
    Ok(logsql_to_sample(results))
}

pub async fn log_query_data(
    stream: &LogStream,
    dash: &Dashboard,
    query_span: Option<SpanConfig>,
) -> Result<LogQueryResult> {
    debug!(?stream.log_backend, "Getting results for log_backend");
    match stream.log_backend {
        LogBackend::Loki => loki_query_data(stream, dash, query_span).await,
        LogBackend::VictoriaLogs => victorialogs_query_data(stream, dash, query_span).await,
    }
}

fn duration_from_string(duration_string: &str) -> Option<Duration> {
    match parse_duration::parse(duration_string) {
        Ok(d) => match Duration::from_std(d) {
            Ok(d) => Some(d),
            Err(e) => {
                error!(err = ?e, "specified Duration is out of bounds");
                return None;
            }
        },
        Err(e) => {
            error!(
                err = ?e,
                "Failed to parse duration"
            );
            return None;
        }
    }
}

fn parse_span(span: &Option<SpanConfig>) -> Option<(DateTime<Utc>, Duration, Duration)> {
    if span.is_none() {
        return None;
    }
    let span = span.as_ref().unwrap();
    let duration = match duration_from_string(&span.duration) {
        Some(d) => d,
        None => {
            error!("Invalid query duration not assigning span to to graph query");
            return None;
        }
    };
    let step_duration = match duration_from_string(&span.step_duration) {
        Some(d) => d,
        None => {
            error!("Invalid query step resolution not assigning span to to graph query");
            return None;
        }
    };
    let end = if span.end == "now" {
        Utc::now()
    } else if let Ok(end) = DateTime::parse_from_rfc3339(&span.end) {
        end.to_utc()
    } else {
        error!(?span.end, "Invalid DateTime using current time.");
        Utc::now()
    };
    Some((end, duration, step_duration))
}

/// Resolves the effective time span using precedence: query params > item-level > dashboard-level.
fn resolve_span(
    query_span: &Option<SpanConfig>,
    item_span: &Option<SpanConfig>,
    dash_span: &Option<SpanConfig>,
) -> Option<(DateTime<Utc>, Duration, Duration)> {
    parse_span(query_span)
        .or_else(|| parse_span(item_span))
        .or_else(|| parse_span(dash_span))
}

impl Graph {
    fn get_prom_query_connection<'conn, 'graph: 'conn>(
        &'graph self,
        plot: &'graph SubPlot,
        span: Option<(DateTime<Utc>, Duration, Duration)>,
        filters: &'graph Option<HashMap<&'graph str, &'graph str>>,
    ) -> PromQueryConn<'conn> {
        let mut conn = PromQueryConn::new(
            &plot.source,
            &plot.query,
            self.query_type.clone(),
            plot.config.clone(),
        );
        if let Some(filters) = filters {
            conn = conn.with_filters(filters);
        }
        if let Some((end, duration, step_duration)) = span {
            conn = conn.with_span(end, duration, step_duration);
        }
        conn
    }

    fn get_victorialogs_stats_connection<'conn, 'graph: 'conn>(
        &'graph self,
        plot: &'graph SubPlot,
        span: Option<(DateTime<Utc>, Duration, Duration)>,
    ) -> LogsqlStatsConn<'conn> {
        let mut conn = LogsqlStatsConn::new(
            &plot.source,
            &plot.query,
            self.query_type.clone(),
            plot.config.clone(),
        );
        if let Some((end, duration, step_duration)) = span {
            conn = conn.with_span(end, duration, step_duration);
        }
        conn
    }
}

impl LogStream {
    pub fn get_loki_query_connection<'conn, 'stream: 'conn>(
        &'stream self,
        dash_span: &'stream Option<SpanConfig>,
        query_span: &'stream Option<SpanConfig>,
    ) -> LokiConn<'conn> {
        debug!(
            query = self.query,
            source = self.source,
            "Getting loki query connection for log streams",
        );
        let mut conn = LokiConn::new(&self.source, &self.query, self.query_type.clone());
        if let Some((end, duration, step_duration)) = resolve_span(query_span, &self.span, dash_span) {
            conn = conn.with_span(end, duration, step_duration);
        }
        if let Some(limit) = self.limit {
            conn = conn.with_limit(limit);
        }
        conn
    }

    pub fn get_victorialogs_query_connection<'conn, 'stream: 'conn>(
        &'stream self,
        dash_span: &'stream Option<SpanConfig>,
        query_span: &'stream Option<SpanConfig>,
    ) -> LogsqlConn<'conn> {
        debug!(
            query = self.query,
            source = self.source,
            "Getting victorialogs query connection for log streams",
        );
        let mut conn = LogsqlConn::new(&self.source, &self.query, self.query_type.clone());
        if let Some((end, duration, step_duration)) = resolve_span(query_span, &self.span, dash_span) {
            conn = conn.with_span(end, duration, step_duration);
        }
        if let Some(limit) = self.limit {
            conn = conn.with_limit(limit);
        }
        conn
    }
}

pub fn read_dashboard_list(path: &Path) -> anyhow::Result<Vec<Dashboard>> {
    let f = std::fs::File::open(path)?;
    Ok(serde_yml::from_reader(f)?)
}
