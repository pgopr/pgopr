/*
 * Eclipse Public License - v 2.0
 *
 *   THE ACCOMPANYING PROGRAM IS PROVIDED UNDER THE TERMS OF THIS ECLIPSE
 *   PUBLIC LICENSE ("AGREEMENT"). ANY USE, REPRODUCTION OR DISTRIBUTION
 *   OF THE PROGRAM CONSTITUTES RECIPIENT'S ACCEPTANCE OF THIS AGREEMENT.
 */

mod cleanup;
mod config;
mod status;
mod topology;

use crate::crd::v1::{PgMonetaSpec, pgopr};
use crate::manager::{self, ResourceManager};
use crate::workload::{DeploymentConfig, PG18_PRIMARY_IMAGE, PG18_REPLICA_IMAGE};
use crate::{Error, persistent, pgexporter, pgmoneta, primary, replica, services};
use config::ConfigResult;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Secret};
use kube::{Api, Client};
use std::sync::Arc;
use topology::{ClusterMember, ClusterTopology};

/// Cluster represents the desired state of a PostgreSQL Star Configuration
pub struct Cluster {
    manager: ResourceManager,
}

impl Cluster {
    /// Creates a new Cluster manager instance.
    ///
    /// # Arguments
    /// - `client` - The Kubernetes client to use for resource operations.
    pub fn new(client: Client) -> Self {
        Self {
            manager: ResourceManager::new(client),
        }
    }

    /// Reconciles the desired state of the cluster and updates the PgOpr status.
    ///
    /// # Arguments
    /// - `pgopr` - The PgOpr resource defining the cluster state.
    pub async fn reconcile_state(&self, pgopr: Arc<pgopr>) -> Result<(), Error> {
        let topology = ClusterTopology::from_pgopr(&pgopr);

        let version = pgopr.spec.version.as_deref().unwrap_or("18");
        if version != "18" {
            let err = Error::UnsupportedPostgresVersion(version.to_string());
            let status = status::invalid_spec(&pgopr, err.to_string());
            self.patch_status(&topology, status).await?;
            return Ok(());
        }

        if pgopr.spec.storage == 0 {
            let status = status::invalid_spec(&pgopr, "storage must be positive".to_string());
            self.patch_status(&topology, status).await?;
            return Ok(());
        }

        if pgopr
            .spec
            .pgmoneta
            .as_ref()
            .is_some_and(|m| m.storage == Some(0))
        {
            let status =
                status::invalid_spec(&pgopr, "pgmoneta storage must be positive".to_string());
            self.patch_status(&topology, status).await?;
            return Ok(());
        }

        let config_info = if let Some(config) = &pgopr.spec.config {
            match config::sync_config(&self.manager, &pgopr, config).await {
                Ok(info) => Some(info),
                Err(err @ Error::UserInputError(_)) => {
                    let status = status::invalid_spec(&pgopr, err.to_string());
                    self.patch_status(&topology, status).await?;
                    return Ok(());
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };

        self.sync_topology(&pgopr, &topology, config_info).await?;

        let status = status::observe(&self.manager, &topology, &pgopr).await?;
        self.patch_status(&topology, status).await?;

        Ok(())
    }

    async fn patch_status(
        &self,
        topology: &ClusterTopology,
        status: crate::crd::v1::PgOprStatus,
    ) -> Result<(), Error> {
        let pgopr_api: Api<pgopr> =
            Api::namespaced(self.manager.get_client(), topology.namespace());
        let ps = kube::api::PatchParams::apply(manager::MANAGER_NAME);
        let api_version = format!("{}/{}", manager::API_GROUP, manager::VERSION_PGOPR);

        let _ = pgopr_api
            .patch_status(
                topology.name(),
                &ps,
                &kube::api::Patch::Apply(serde_json::json!({
                    "apiVersion": api_version,
                    "kind": manager::KIND_PGOPR,
                    "status": status
                })),
            )
            .await?;
        Ok(())
    }

    /// Removes replica resources that are no longer needed based on the desired replica count.
    ///
    /// # Arguments
    /// - `name` - The base name of the cluster.
    /// - `namespace` - The namespace where resources reside.
    /// - `desired_replicas` - The number of replicas requested in the spec.
    pub async fn cleanup_stale_replicas(
        &self,
        name: &str,
        namespace: &str,
        desired_replicas: u32,
    ) -> Result<(), Error> {
        cleanup::stale_replicas(&self.manager, name, namespace, desired_replicas).await
    }

    /// Deletes all Kubernetes resources belonging to the cluster.
    ///
    /// # Arguments
    /// - `pgopr` - The PgOpr resource being cleaned up.
    pub async fn cleanup_all(&self, pgopr: &pgopr) -> Result<(), Error> {
        let topology = ClusterTopology::from_pgopr(pgopr);
        cleanup::all(&self.manager, &topology).await
    }

    async fn sync_topology(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
        config_info: Option<ConfigResult>,
    ) -> Result<(), Error> {
        let primary = topology.primary();

        let primary_config = DeploymentConfig {
            image: PG18_PRIMARY_IMAGE,
            resources: pgopr.spec.resources.as_ref(),
            config_map_name: config_info.as_ref().map(|c| c.name.as_str()),
            config_hash: config_info.as_ref().map(|c| c.hash.as_str()),
        };
        self.sync_primary(pgopr, topology, &primary, primary_config)
            .await?;

        for member in topology.replica_members() {
            let replica_config = DeploymentConfig {
                image: PG18_REPLICA_IMAGE,
                resources: pgopr.spec.resources.as_ref(),
                config_map_name: config_info.as_ref().map(|c| c.name.as_str()),
                config_hash: config_info.as_ref().map(|c| c.hash.as_str()),
            };
            self.sync_replica(pgopr, topology, &member, replica_config)
                .await?;
        }

        self.cleanup_stale_replicas(topology.name(), topology.namespace(), topology.replicas())
            .await?;

        if let Some(pgmoneta_spec) = &pgopr.spec.pgmoneta {
            self.sync_pgmoneta(pgopr, topology, pgmoneta_spec).await?;
        } else {
            self.cleanup_pgmoneta(topology).await?;
        }

        if pgopr.spec.pgexporter.is_some() {
            self.sync_pgexporter(pgopr, topology).await?
        } else {
            self.cleanup_pgexporter(topology).await?
        }

        Ok(())
    }

    async fn sync_primary(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
        member: &ClusterMember,
        config: DeploymentConfig<'_>,
    ) -> Result<(), Error> {
        self.sync_storage(pgopr, topology, member).await?;

        let deployment = primary::build(member.name(), topology.namespace(), config);
        self.manager.sync(pgopr, deployment).await?;

        let service = services::build(member.name(), topology.namespace(), 5432);
        self.manager.sync(pgopr, service).await?;

        Ok(())
    }

    async fn sync_replica(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
        member: &ClusterMember,
        config: DeploymentConfig<'_>,
    ) -> Result<(), Error> {
        self.sync_storage(pgopr, topology, member).await?;

        let slot_name = member.slot_name().ok_or_else(|| {
            Error::UserInputError(format!("Replica {} is missing a slot name", member.name()))
        })?;
        let deployment = replica::build(
            member.name(),
            topology.name(),
            topology.namespace(),
            slot_name,
            config,
        );
        self.manager.sync(pgopr, deployment).await?;

        let service = services::build(member.name(), topology.namespace(), 5432);
        self.manager.sync(pgopr, service).await?;

        Ok(())
    }

    async fn sync_storage(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
        member: &ClusterMember,
    ) -> Result<(), Error> {
        let pv = persistent::build_pv(
            &member.pv_name(),
            topology.storage(),
            member.name(),
            member.host_path(),
            topology.name(),
        );
        self.manager.sync_cluster(pv).await?;

        let pvc = persistent::build_pvc(
            &member.pvc_name(),
            topology.namespace(),
            topology.storage(),
            member.name(),
        );
        self.manager.sync(pgopr, pvc).await?;

        Ok(())
    }

    async fn sync_pgmoneta(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
        spec: &PgMonetaSpec,
    ) -> Result<(), Error> {
        let storage = spec.storage.unwrap_or(10);
        let host_path = format!("/tmp/kind-pgmoneta-{}", topology.name());

        let pv = persistent::build_pgmoneta_pv(
            &topology.pgmoneta_pv_name(),
            storage,
            &host_path,
            topology.name(),
        );
        self.manager.sync_cluster(pv).await?;

        let pvc = persistent::build_pvc(
            &topology.pgmoneta_pvc_name(),
            topology.namespace(),
            storage,
            &topology.pgmoneta_name(),
        );
        self.manager.sync(pgopr, pvc).await?;

        let secret = pgmoneta::build_secret(
            &topology.pgmoneta_secret_name(),
            topology.namespace(),
            "backup_pass",
        );
        self.manager.sync(pgopr, secret).await?;

        let deployment = pgmoneta::build_deployment(
            &topology.pgmoneta_name(),
            topology.namespace(),
            topology.name(),
            &topology.pgmoneta_pvc_name(),
            &topology.pgmoneta_secret_name(),
        );
        self.manager.sync(pgopr, deployment).await?;

        Ok(())
    }

    async fn cleanup_pgmoneta(&self, topology: &ClusterTopology) -> Result<(), Error> {
        self.manager
            .delete::<Deployment>(&topology.pgmoneta_name(), topology.namespace())
            .await?;
        self.manager
            .delete::<PersistentVolumeClaim>(&topology.pgmoneta_pvc_name(), topology.namespace())
            .await?;
        self.manager
            .delete::<Secret>(&topology.pgmoneta_secret_name(), topology.namespace())
            .await?;
        self.manager
            .delete_cluster::<PersistentVolume>(&topology.pgmoneta_pv_name())
            .await?;

        Ok(())
    }
    async fn sync_pgexporter(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
    ) -> Result<(), Error> {
        let secret = pgexporter::build_secret(
            &topology.pgexporter_secret_name(),
            topology.namespace(),
            "pgexporter_pass",
        );
        self.manager.sync(pgopr, secret).await?;

        let deployment = pgexporter::build_deployment(
            &topology.pgexporter_name(),
            topology.namespace(),
            topology.name(),
            &topology.pgexporter_secret_name(),
            pgopr
                .spec
                .pgexporter
                .as_ref()
                .and_then(|s| s.resources.as_ref()),
        );
        self.manager.sync(pgopr, deployment).await?;
        let svc = services::build(&topology.pgexporter_name(), topology.namespace(), 5002);
        self.manager.sync(pgopr, svc).await?;

        if pgopr
            .spec
            .pgexporter
            .as_ref()
            .and_then(|s| s.monitoring.as_ref())
            .is_some()
        {
            self.sync_pgexporter_monitoring(pgopr, topology).await?
        } else {
            self.cleanup_pgexporter_monitoring(topology).await?
        }

        Ok(())
    }

    async fn cleanup_pgexporter(&self, topology: &ClusterTopology) -> Result<(), Error> {
        self.manager
            .delete::<Deployment>(&topology.pgexporter_name(), topology.namespace())
            .await?;
        self.manager
            .delete::<Secret>(&topology.pgexporter_secret_name(), topology.namespace())
            .await?;

        Ok(())
    }
    async fn sync_pgexporter_monitoring(
        &self,
        pgopr: &Arc<pgopr>,
        topology: &ClusterTopology,
    ) -> Result<(), Error> {
        let deployment = pgexporter::build_monitoring_deployment(
            &topology.pgexporter_mon_name(),
            topology.namespace(),
            &topology.pgexporter_name(),
            pgopr
                .spec
                .pgexporter
                .as_ref()
                .and_then(|s| s.monitoring.as_ref())
                .and_then(|m| m.resources.as_ref()),
        );
        self.manager.sync(pgopr, deployment).await?;
        Ok(())
    }
    async fn cleanup_pgexporter_monitoring(&self, topology: &ClusterTopology) -> Result<(), Error> {
        self.manager
            .delete::<Deployment>(&topology.pgexporter_mon_name(), topology.namespace())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::v1::{PgMonetaSpec, PgOprSpec};
    use kube::core::ObjectMeta;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        body: String,
    }

    async fn spawn_mock_k8s() -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let raw_path = parts.next().unwrap_or("");
                    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

                    let body_str = if let Some(idx) = req_str.find("\r\n\r\n") {
                        req_str[idx + 4..].to_string()
                    } else {
                        String::new()
                    };

                    recorded.lock().unwrap().push(RecordedRequest {
                        method,
                        path: path.clone(),
                        body: body_str,
                    });

                    let resp_body = if path.ends_with("/status") {
                        r#"{"kind":"pgopr","apiVersion":"pgopr.io/v1","metadata":{"name":"testcluster","namespace":"default"},"spec":{"storage":5},"status":{"phase":"Failed"}}"#
                    } else {
                        r#"{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Success"}"#
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}"), requests)
    }

    fn test_resource(spec: PgOprSpec) -> Arc<pgopr> {
        Arc::new(pgopr {
            metadata: ObjectMeta {
                name: Some("testcluster".to_string()),
                namespace: Some("default".to_string()),
                uid: Some("uid-1".to_string()),
                ..Default::default()
            },
            spec,
            status: None,
        })
    }

    #[tokio::test]
    async fn test_reconcile_state_sets_invalid_spec_when_storage_is_zero() {
        let (url, requests) = spawn_mock_k8s().await;
        let client = Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let cluster = Cluster::new(client);
        let resource = test_resource(PgOprSpec {
            version: None,
            storage: 0,
            replicas: None,
            resources: None,
            config: None,
            pgmoneta: None,
            pgexporter: None,
        });

        cluster.reconcile_state(resource).await.unwrap();

        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "expected only status patch, got: {reqs:?}");
        assert_eq!(reqs[0].method, "PATCH");
        assert!(reqs[0].path.ends_with("/status"));
        assert!(reqs[0].body.contains("Failed"));
        assert!(reqs[0].body.contains("InvalidSpec"));
        assert!(reqs[0].body.contains("storage must be positive"));
    }

    #[tokio::test]
    async fn test_reconcile_state_sets_invalid_spec_when_pgmoneta_storage_is_zero() {
        let (url, requests) = spawn_mock_k8s().await;
        let client = Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let cluster = Cluster::new(client);
        let resource = test_resource(PgOprSpec {
            version: None,
            storage: 5,
            replicas: None,
            resources: None,
            config: None,
            pgmoneta: Some(PgMonetaSpec { storage: Some(0) }),
            pgexporter: None,
        });

        cluster.reconcile_state(resource).await.unwrap();

        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "expected only status patch, got: {reqs:?}");
        assert_eq!(reqs[0].method, "PATCH");
        assert!(reqs[0].path.ends_with("/status"));
        assert!(reqs[0].body.contains("Failed"));
        assert!(reqs[0].body.contains("InvalidSpec"));
        assert!(reqs[0].body.contains("pgmoneta storage must be positive"));
    }

    #[tokio::test]
    async fn test_reconcile_state_sets_invalid_spec_when_config_is_invalid() {
        let (url, requests) = spawn_mock_k8s().await;
        let client = Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let cluster = Cluster::new(client);
        let resource = test_resource(PgOprSpec {
            version: None,
            storage: 5,
            replicas: None,
            resources: None,
            config: Some(BTreeMap::from([(String::new(), "on".to_string())])),
            pgmoneta: None,
            pgexporter: None,
        });

        cluster.reconcile_state(resource).await.unwrap();

        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "expected only status patch, got: {reqs:?}");
        assert_eq!(reqs[0].method, "PATCH");
        assert!(reqs[0].path.ends_with("/status"));
        assert!(reqs[0].body.contains("Failed"));
        assert!(reqs[0].body.contains("InvalidSpec"));
        assert!(reqs[0].body.contains("Invalid PostgreSQL config key"));
    }

    #[tokio::test]
    async fn test_reconcile_state_sets_invalid_spec_when_version_is_unsupported() {
        let (url, requests) = spawn_mock_k8s().await;
        let client = Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let cluster = Cluster::new(client);
        let resource = test_resource(PgOprSpec {
            version: Some("17".to_string()),
            storage: 5,
            replicas: None,
            resources: None,
            config: None,
            pgmoneta: None,
            pgexporter: None,
        });

        cluster.reconcile_state(resource).await.unwrap();

        let reqs = requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "expected only status patch, got: {reqs:?}");
        assert_eq!(reqs[0].method, "PATCH");
        assert!(reqs[0].path.ends_with("/status"));
        assert!(reqs[0].body.contains("Failed"));
        assert!(reqs[0].body.contains("InvalidSpec"));
        assert!(reqs[0].body.contains("Unsupported PostgreSQL version: 17"));
    }
}
