//! Asking nsqlookupd which nsqds there are.

use std::time::Duration;

use serde::Deserialize;

/// How often nsqlookupd is asked again.
pub(crate) const LOOKUP_INTERVAL: Duration = Duration::from_secs(30);

/// How long asking may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Lookup {
    client: reqwest::Client,
}

impl Lookup {
    pub fn new() -> Lookup {
        Lookup {
            client: reqwest::Client::builder()
                .timeout(LOOKUP_TIMEOUT)
                .build()
                .expect("an HTTP client"),
        }
    }

    /// The TCP addresses of the nsqds the nsqlookupd at `lookupd` knows of:
    /// all of them (`/nodes`), or those that have `topic` (`/lookup`).
    pub async fn nsqds(&self, lookupd: &str, topic: Option<&str>) -> Result<Vec<String>, String> {
        let req = match topic {
            Some(topic) => self
                .client
                .get(format!("{lookupd}/lookup"))
                .query(&[("topic", topic)]),
            None => self.client.get(format!("{lookupd}/nodes")),
        };
        let resp = req
            .header("Accept", "application/vnd.nsq; version=1.0")
            .send()
            .await
            .map_err(|e| format!("asking nsqlookupd at {lookupd} failed: {e}"))?;
        // A topic no nsqd has yet.
        if topic.is_some() && resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            return Err(format!(
                "nsqlookupd at {lookupd} answered {}",
                resp.status()
            ));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("reading nsqlookupd at {lookupd}'s answer failed: {e}"))?;
        parse(&body).map_err(|e| format!("nsqlookupd at {lookupd}'s answer: {e}"))
    }
}

/// The nsqds several nsqlookupds list, together.
pub(crate) struct Listing {
    pub nsqds: Vec<String>,
    /// Whether every nsqlookupd answered. When one did not, an nsqd only it
    /// knows of is missing, and is not to be taken as gone.
    pub complete: bool,
}

impl Lookup {
    /// The nsqds the nsqlookupds at `lookupds` know of, as
    /// [`Lookup::nsqds`]; `None` when none answered.
    pub async fn listing(&self, lookupds: &[String], topic: Option<&str>) -> Option<Listing> {
        let mut nsqds = Vec::new();
        let (mut answered, mut complete) = (false, true);
        for lookupd in lookupds {
            match self.nsqds(lookupd, topic).await {
                Ok(found) => {
                    answered = true;
                    nsqds.extend(found);
                }
                Err(err) => {
                    tracing::warn!("{err}");
                    complete = false;
                }
            }
        }
        answered.then_some(Listing { nsqds, complete })
    }
}

/// The nsqds in an answer from `/lookup` or `/nodes`: as nsqlookupd 1.0 and
/// later answers, or wrapped in `data`, as before.
fn parse(body: &[u8]) -> Result<Vec<String>, serde_json::Error> {
    #[derive(Deserialize)]
    struct Producers {
        producers: Vec<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        broadcast_address: String,
        tcp_port: u16,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Answer {
        Current(Producers),
        Legacy { data: Producers },
    }
    let (Answer::Current(producers) | Answer::Legacy { data: producers }) =
        serde_json::from_slice(body)?;
    Ok(producers
        .producers
        .into_iter()
        .map(|node| {
            if node.broadcast_address.contains(':') {
                format!("[{}]:{}", node.broadcast_address, node.tcp_port)
            } else {
                format!("{}:{}", node.broadcast_address, node.tcp_port)
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nsqds_are_read_from_either_form_of_answer() {
        let current = br#"{"channels":["c"],"producers":[
            {"remote_address":"10.0.0.1:5000","hostname":"a","broadcast_address":"nsq-a","tcp_port":4150,"http_port":4151,"version":"1.3.0"},
            {"broadcast_address":"fd00::1","tcp_port":4150}
        ]}"#;
        assert_eq!(
            parse(current).unwrap(),
            vec!["nsq-a:4150".to_string(), "[fd00::1]:4150".to_string()]
        );
        let legacy = br#"{"status_code":200,"status_txt":"OK","data":{"producers":[
            {"broadcast_address":"nsq-b","tcp_port":4250}
        ]}}"#;
        assert_eq!(parse(legacy).unwrap(), vec!["nsq-b:4250".to_string()]);
    }
}
