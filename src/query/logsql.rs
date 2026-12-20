// Copyright 2024 Jeremy Wall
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
use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use chrono::prelude::*;
use reqwest;
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use crate::dashboard::PlotConfig;
use crate::query::Table;

use super::{DataPoint, LogLine, LogQueryResult, MetricsQueryResult, QueryType, TimeSpan};

#[derive(Serialize, Deserialize, Debug)]
pub struct LogsqlResult {
    #[serde(rename = "_msg")]
    pub msg: Option<String>,
    #[serde(rename = "_stream")]
    pub stream: Option<String>,
    #[serde(rename = "_time")]
    pub time: Option<String>,
    #[serde(flatten)]
    pub fields: HashMap<String, serde_json::Value>,
}


pub fn logsql_to_sample(results: Vec<LogsqlResult>) -> LogQueryResult {
    if let Some(first) = results.first() {
        if first.msg.is_none() {
            // convert into a LogQueryResult::Fields
            let mut header = BTreeSet::from_iter(first.fields.keys().cloned());
            let mut rows = vec![]; 
            for result in &results {
                if result.fields.len() > header.len() {
                    for k in result.fields.keys() {
                        header.insert(k.clone());
                    }
                }
            }
            for result in results {
                let row = header.iter().map(|h| {
                    result.fields.get(h)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                }).collect();
                rows.push(row);
            }
            LogQueryResult::Fields(Table { 
                header: header.into_iter().collect(), 
                rows 
            })
        } else {
            // Process as stream instant logs
            let mut values = Vec::with_capacity(results.len());
            for result in results {
                let timestamp = result.time.as_ref()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|dt| dt.timestamp_nanos_opt().unwrap_or(0) as f64)
                    .unwrap_or_else(|| {
                        error!("Invalid timestamp format: {:?}", result.time);
                        0.0
                    });
                    
                let mut labels = HashMap::new();
                if let Some(stream) = result.stream { 
                    labels.insert("stream".to_string(), stream); 
                }
                
                for (key, value) in result.fields {
                    if let Some(string_val) = value.as_str() {
                        labels.insert(key, string_val.to_string());
                    }
                }
                
                values.push((
                    labels,
                    LogLine {
                        timestamp,
                        line: result.msg.unwrap_or_else(|| Default::default()),
                    },
                ));
            }
            LogQueryResult::StreamInstant(values)
        }
    } else {
        // Empty results case
        LogQueryResult::Fields(Table { 
            header: vec![], 
            rows: vec![] 
        })
    }
}


pub struct LogsqlConn<'conn> {
    url: &'conn str,
    query: &'conn str,
    span: Option<TimeSpan>,
    limit: Option<usize>,
}

const QUERY_API_PATH: &'static str = "/select/logsql/query";

impl<'conn> LogsqlConn<'conn> {
    /// Creates a new VictoriaLogs connection. Note: `query_type` is accepted for API
    /// consistency with other backends but is ignored — VictoriaLogs uses a single
    /// endpoint for all query types.
    pub fn new<'a: 'conn>(url: &'a str, query: &'a str, _query_type: QueryType) -> Self {
        Self {
            url,
            query,
            span: None,
            limit: None,
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_span(
        mut self,
        end: DateTime<Utc>,
        duration: chrono::Duration,
        step: chrono::Duration,
    ) -> Self {
        self.span = Some(TimeSpan {
            end,
            duration,
            step_seconds: step.num_seconds(),
        });
        self
    }

    pub async fn get_results(&self) -> Result<Vec<LogsqlResult>> {
        let url = format!("{}{}", self.url, QUERY_API_PATH);
        let client = reqwest::Client::new();
        
        // Build form data for POST request using owned strings
        let mut form_data = vec![("query".to_string(), self.query.to_string())];
        
        if let Some(limit) = self.limit {
            form_data.push(("limit".to_string(), limit.to_string()));
        }
        
        // VictoriaLogs uses the same endpoint for both scalar and range queries
        // Time range is controlled by start/end parameters
        if let Some(span) = &self.span {
            let start = span.end - span.duration;
            form_data.push(("start".to_string(), start.to_rfc3339()));
            form_data.push(("end".to_string(), span.end.to_rfc3339()));
        }
        
        let req = client.post(url).form(&form_data);
        
        debug!(?req, "Building logsql POST reqwest client");
        debug!(?form_data, "Form data for VictoriaLogs query");

        debug!("Sending POST request");
        let response = req.send().await?;
        let text = response.text().await?;
        
        debug!("Raw response from VictoriaLogs: {}", text);
        
        let mut results = Vec::new();
        for line in text.lines() {
            if !line.trim().is_empty() {
                match serde_json::from_str::<LogsqlResult>(line) {
                    Ok(result) => results.push(result),
                    Err(e) => error!("Failed to parse LogsqlResult: {} for line: {}", e, line),
                }
            }
        }
        
        Ok(results)
    }

}

const STATS_QUERY_API_PATH: &str = "/select/logsql/stats_query";
const STATS_QUERY_RANGE_API_PATH: &str = "/select/logsql/stats_query_range";

/// The body of a VictoriaLogs stats_query or stats_query_range response. It
/// has the same shape as a Prometheus query response.
#[derive(Deserialize, Debug)]
struct StatsResponse {
    status: String,
    data: StatsData,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "resultType", content = "result", rename_all = "lowercase")]
enum StatsData {
    Matrix(Vec<StatsSeries>),
    Vector(Vec<StatsSample>),
}

#[derive(Deserialize, Debug)]
struct StatsSeries {
    metric: HashMap<String, String>,
    values: Vec<(f64, String)>,
}

#[derive(Deserialize, Debug)]
struct StatsSample {
    metric: HashMap<String, String>,
    value: (f64, String),
}

fn stats_point((timestamp, value): (f64, String)) -> Result<DataPoint> {
    let value = value
        .parse::<f64>()
        .map_err(|e| anyhow::anyhow!("Invalid stats value {:?}: {}", value, e))?;
    Ok(DataPoint { timestamp, value })
}

fn stats_to_samples(body: &str, meta: PlotConfig) -> Result<MetricsQueryResult> {
    let response: StatsResponse = serde_json::from_str(body)?;
    if response.status != "success" {
        anyhow::bail!("VictoriaLogs stats query returned status: {}", response.status);
    }
    Ok(match response.data {
        StatsData::Matrix(series) => MetricsQueryResult::Series(
            series
                .into_iter()
                .map(|s| {
                    let points = s
                        .values
                        .into_iter()
                        .map(stats_point)
                        .collect::<Result<Vec<_>>>()?;
                    Ok((s.metric, meta.clone(), points))
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        StatsData::Vector(samples) => MetricsQueryResult::Scalar(
            samples
                .into_iter()
                .map(|s| Ok((s.metric, meta.clone(), stats_point(s.value)?)))
                .collect::<Result<Vec<_>>>()?,
        ),
    })
}

/// A graph plot that gets its data from a LogsQL query with a `stats` pipe.
/// Range graphs use stats_query_range, with one point for each step. Scalar
/// graphs use stats_query at the end of the span.
pub struct LogsqlStatsConn<'conn> {
    url: &'conn str,
    query: &'conn str,
    query_type: QueryType,
    span: Option<TimeSpan>,
    pub meta: PlotConfig,
}

impl<'conn> LogsqlStatsConn<'conn> {
    pub fn new<'a: 'conn>(
        url: &'a str,
        query: &'a str,
        query_type: QueryType,
        meta: PlotConfig,
    ) -> Self {
        Self {
            url,
            query,
            query_type,
            span: None,
            meta,
        }
    }

    pub fn with_span(
        mut self,
        end: DateTime<Utc>,
        duration: chrono::Duration,
        step: chrono::Duration,
    ) -> Self {
        self.span = Some(TimeSpan {
            end,
            duration,
            step_seconds: step.num_seconds(),
        });
        self
    }

    pub async fn get_results(self) -> Result<MetricsQueryResult> {
        // With no span, use the same default as the Prometheus plots: the
        // last 10 minutes in 30 second steps.
        let (end, duration, step_seconds) = match &self.span {
            Some(span) => (span.end, span.duration, span.step_seconds),
            None => (Utc::now(), chrono::Duration::minutes(10), 30),
        };
        let mut form_data = vec![("query", self.query.to_string())];
        let path = match self.query_type {
            QueryType::Range => {
                form_data.push(("start", (end - duration).to_rfc3339()));
                form_data.push(("end", end.to_rfc3339()));
                form_data.push(("step", format!("{}s", step_seconds)));
                STATS_QUERY_RANGE_API_PATH
            }
            QueryType::Scalar => {
                form_data.push(("time", end.to_rfc3339()));
                STATS_QUERY_API_PATH
            }
        };
        let url = format!("{}{}", self.url.trim_end_matches('/'), path);
        debug!(?url, ?form_data, "Sending VictoriaLogs stats query");
        let response = reqwest::Client::new()
            .post(url)
            .form(&form_data)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            anyhow::bail!("VictoriaLogs stats query failed with {}: {}", status, body);
        }
        stats_to_samples(&body, self.meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> PlotConfig {
        serde_json::from_str("{}").unwrap()
    }

    #[test]
    fn stats_matrix_becomes_series() {
        let body = r#"{"status":"success","data":{"resultType":"matrix","result":[
            {"metric":{"__name__":"requests","ua":"curl/8.0","status":"200"},
             "values":[[1797656400,"2"],[1797658200,"5"]]}]}}"#;
        match stats_to_samples(body, meta()).unwrap() {
            MetricsQueryResult::Series(series) => {
                assert_eq!(series.len(), 1);
                let (labels, _, points) = &series[0];
                assert_eq!(labels.get("ua").map(String::as_str), Some("curl/8.0"));
                assert_eq!(labels.get("status").map(String::as_str), Some("200"));
                assert_eq!(points.len(), 2);
                assert_eq!(points[1].timestamp, 1797658200.0);
                assert_eq!(points[1].value, 5.0);
            }
            _ => panic!("expected a Series result"),
        }
    }

    #[test]
    fn stats_vector_becomes_scalar() {
        let body = r#"{"status":"success","data":{"resultType":"vector","result":[
            {"metric":{"__name__":"requests","status":"404"},"value":[1797658200,"7"]}]}}"#;
        match stats_to_samples(body, meta()).unwrap() {
            MetricsQueryResult::Scalar(samples) => {
                assert_eq!(samples.len(), 1);
                assert_eq!(samples[0].2.value, 7.0);
            }
            _ => panic!("expected a Scalar result"),
        }
    }

    #[test]
    fn stats_bad_value_is_an_error() {
        let body = r#"{"status":"success","data":{"resultType":"vector","result":[
            {"metric":{},"value":[1797658200,"many"]}]}}"#;
        assert!(stats_to_samples(body, meta()).is_err());
    }
}
