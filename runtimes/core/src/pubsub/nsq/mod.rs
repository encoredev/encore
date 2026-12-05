use std::sync::Arc;

use crate::encore::parser::meta::v1 as meta;
use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::nsq::sub::NsqSubscription;
use crate::pubsub::nsq::topic::NsqTopic;

mod sub;
mod topic;

#[derive(Debug)]
pub struct Cluster {
    /// TCP addresses of the nsqd instances to publish to, and to consume from
    /// when no nsqlookupd is configured.
    nsqd: Vec<String>,
    /// HTTP addresses of the nsqlookupd instances that subscriptions use to
    /// find the nsqd instances to consume from.
    lookupd: Vec<String>,
}

impl Cluster {
    /// Creates a cluster from the configured hosts. Hosts starting with
    /// `http://` are nsqlookupd addresses, the rest are nsqd addresses.
    pub fn new(hosts: &[String]) -> Self {
        let (lookupd, nsqd) = hosts
            .iter()
            .cloned()
            .partition(|host| is_lookupd_address(host));
        Self { nsqd, lookupd }
    }
}

fn is_lookupd_address(host: &str) -> bool {
    host.starts_with("http://")
}

impl pubsub::Cluster for Cluster {
    fn topic(
        &self,
        cfg: &pb::PubSubTopic,
        _publisher_id: xid::Id,
    ) -> Arc<dyn pubsub::Topic + 'static> {
        Arc::new(NsqTopic::new(&self.nsqd, cfg))
    }

    fn subscription(
        &self,
        cfg: &pb::PubSubSubscription,
        meta: &meta::pub_sub_topic::Subscription,
    ) -> Arc<dyn pubsub::Subscription + 'static> {
        Arc::new(NsqSubscription::new(&self.nsqd, &self.lookupd, cfg, meta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|h| h.to_string()).collect()
    }

    #[test]
    fn single_host() {
        let cluster = Cluster::new(&hosts(&["nsqd:4150"]));
        assert_eq!(cluster.nsqd, hosts(&["nsqd:4150"]));
        assert!(cluster.lookupd.is_empty());
    }

    #[test]
    fn nsqd_and_lookupd_hosts() {
        let cluster = Cluster::new(&hosts(&[
            "nsqd-0:4150",
            "http://lookupd-0:4161",
            "nsqd-1:4150",
            "http://lookupd-1:4161",
        ]));
        assert_eq!(cluster.nsqd, hosts(&["nsqd-0:4150", "nsqd-1:4150"]));
        assert_eq!(
            cluster.lookupd,
            hosts(&["http://lookupd-0:4161", "http://lookupd-1:4161"])
        );
    }
}
