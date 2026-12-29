use crate::k8s::contexts::ClusterPool;
use crate::k8s::runtime;
use anyhow::{Result, anyhow};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, DynamicObject, ListParams};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::task::AbortHandle;

#[derive(Debug, Clone)]
pub struct PortForwardEntry {
    pub id: String,
    pub context: String,
    pub namespace: String,
    pub kind: String,
    pub name: String,
    pub local_port: u16,
    pub target_port: u16,
}

#[derive(Clone, Default)]
pub struct PortForwardManager {
    inner: Arc<Mutex<HashMap<String, (PortForwardEntry, AbortHandle)>>>,
}

impl PortForwardManager {
    pub fn list(&self) -> Vec<PortForwardEntry> {
        let guard = self.inner.lock().unwrap();
        let mut entries: Vec<_> = guard.values().map(|(e, _)| e.clone()).collect();
        entries.sort_by(|a, b| a.local_port.cmp(&b.local_port));
        entries
    }

    pub fn active_count(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    pub fn stop(&self, id: &str) {
        if let Some((_, handle)) = self.inner.lock().unwrap().remove(id) {
            handle.abort();
        }
    }

    pub fn stop_all(&self) -> usize {
        let mut guard = self.inner.lock().unwrap();
        let count = guard.len();
        for (_, (_, handle)) in guard.drain() {
            handle.abort();
        }
        count
    }

    pub async fn start(
        &self,
        pool: &ClusterPool,
        context: String,
        namespace: String,
        kind: String,
        name: String,
        local_port: u16,
        target_port: u16,
    ) -> Result<PortForwardEntry> {
        let client = pool.client_for(&context).await?;
        let (pod_name, resolved_pod_port) =
            resolve_pod_and_port(&client, &namespace, &kind, &name, target_port).await?;

        let listener = TcpListener::bind(("127.0.0.1", local_port)).await?;
        let actual_local = listener.local_addr()?.port();
        let id = uuid::Uuid::new_v4().to_string();
        let entry = PortForwardEntry {
            id: id.clone(),
            context: context.clone(),
            namespace: namespace.clone(),
            kind: kind.clone(),
            name: name.clone(),
            local_port: actual_local,
            target_port,
        };

        let pods_api: Api<Pod> = Api::namespaced(client, &namespace);
        let handle = runtime::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    break;
                };
                let pods = pods_api.clone();
                let pn = pod_name.clone();
                tokio::spawn(async move {
                    if let Ok(mut pf) = pods.portforward(&pn, &[resolved_pod_port]).await {
                        if let Some(mut upstream) = pf.take_stream(resolved_pod_port) {
                            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
                        }
                        let _ = pf.join().await;
                    }
                });
            }
        });

        self.inner
            .lock()
            .unwrap()
            .insert(id, (entry.clone(), handle.abort_handle()));
        Ok(entry)
    }
}

async fn resolve_pod_and_port(
    client: &kube::Client,
    namespace: &str,
    kind: &str,
    name: &str,
    target_port: u16,
) -> Result<(String, u16)> {
    if kind == "Pod" {
        return Ok((name.to_string(), target_port));
    }

    let (group, version, plural, selector_ptr) = match kind {
        "Service" => ("", "v1", "services", "/spec/selector"),
        "Deployment" => ("apps", "v1", "deployments", "/spec/selector/matchLabels"),
        "StatefulSet" => ("apps", "v1", "statefulsets", "/spec/selector/matchLabels"),
        "DaemonSet" => ("apps", "v1", "daemonsets", "/spec/selector/matchLabels"),
        "ReplicaSet" => ("apps", "v1", "replicasets", "/spec/selector/matchLabels"),
        _ => return Ok((name.to_string(), target_port)),
    };

    let gvk = kube::core::GroupVersionKind::gvk(group, version, kind);
    let mut ar = kube::api::ApiResource::from_gvk(&gvk);
    ar.plural = plural.to_string();
    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &ar);
    let obj = serde_json::to_value(api.get(name).await?)?;

    let selector = obj
        .pointer(selector_ptr)
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some(format!("{k}={}", v.as_str()?)))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("{kind} '{name}' has no pod selector"))?;

    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let list = pods_api.list(&ListParams::default().labels(&selector)).await?;
    let pod = list
        .items
        .into_iter()
        .find(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running"))
        .ok_or_else(|| anyhow!("No running pods found for {kind} '{name}'"))?;
    let pod_name = pod
        .metadata
        .name
        .clone()
        .ok_or_else(|| anyhow!("Matched pod has no name"))?;

    let mut pod_port = target_port;
    if kind == "Service" {
        if let Some(ports) = obj.pointer("/spec/ports").and_then(|v| v.as_array()) {
            if let Some(matched) = ports
                .iter()
                .find(|p| p.get("port").and_then(|v| v.as_u64()) == Some(target_port as u64))
            {
                if let Some(tp_num) = matched.get("targetPort").and_then(|v| v.as_u64()) {
                    if tp_num > 0 && tp_num <= u16::MAX as u64 {
                        pod_port = tp_num as u16;
                    }
                } else if let Some(tp_name) = matched.get("targetPort").and_then(|v| v.as_str()) {
                    if let Some(spec) = pod.spec.as_ref() {
                        'outer: for c in &spec.containers {
                            if let Some(cports) = c.ports.as_ref() {
                                for cp in cports {
                                    if cp.name.as_deref() == Some(tp_name) && cp.container_port > 0 {
                                        pod_port = cp.container_port as u16;
                                        break 'outer;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok((pod_name, pod_port))
}
