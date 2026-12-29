#![allow(dead_code)]
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
};

pub struct Peer {
    child: Child,
    pub info: Value,
    client: reqwest::Client,
}
impl Peer {
    pub fn new(script: &Path) -> Self {
        let mut child = Command::new("python3")
            .arg("-u")
            .arg(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let info = serde_json::from_str(&line).expect("fixture did not start");
        Self {
            child,
            info,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        }
    }
    pub async fn set(&self, value: Value) {
        self.client
            .post(self.info["control"].as_str().unwrap())
            .json(&value)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    pub async fn state(&self) -> Value {
        self.client
            .get(self.info["control"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    pub async fn callback(&self, url: &str) -> Value {
        let response = self.client.get(url).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 302);
        let redirect =
            reqwest::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
        let fields: serde_json::Map<String, Value> = redirect
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
            .collect();
        Value::Object(fields)
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
