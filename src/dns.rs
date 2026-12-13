use std::collections::HashSet;
use std::io::Error;
use tokio::net::lookup_host;
use log::*;
use async_trait::async_trait;

#[async_trait]
#[allow(unused_variables)]
pub trait DNSResolve <'a> {
    fn remote(&self) -> &String;
    fn dns(& self) -> &Vec<String>;
    fn reset_dns(&mut self, d: &[String]) -> usize;
    
    fn on_dns_changed(&self, new_addr: &str) {

    }

    /// The address to dial: the first resolved address, or the configured remote
    /// (`host:port`) when nothing has been resolved yet. Never panics on an empty list.
    fn target(&self) -> String {
        self.dns().first().cloned().unwrap_or_else(|| self.remote().clone())
    }

    async fn resolve(& mut self) -> Result<usize, Error> { 
        let remote = self.remote().clone();
        let res:usize;
        let socka = lookup_host(remote.clone()).await;
        match socka {
            Ok(sk) => {
                let mut last = HashSet::new();
                last.extend(self.dns().clone());
                let mut dns = vec![];
                for addr in sk{
                    let d = addr.to_string();
                    if !last.contains(&d){
                        info!("Resolve {} -> {}", remote, d);
                        self.on_dns_changed(&d);
                    }
                    dns.push(d);
                }
                if dns.is_empty() {
                    warn!("Resolve {} returned no address; keeping {:?}", remote, self.dns());
                    res = self.dns().len();
                } else {
                    res = self.reset_dns(&dns);
                }
            },
            Err(e) => {
                // Keep the last good resolution through a transient lookup failure. Before the
                // first success fall back to the configured `host:port` (dialable as is), not to
                // the bare host name, which carries no port and can never be dialled.
                warn!("Resolve {} failed: {:?}", remote, e);
                if self.dns().is_empty() {
                    let d = vec![remote.clone()];
                    res = self.reset_dns(&d);
                } else {
                    res = self.dns().len();
                }
            }
        }
        Ok(res)
    }    
}


