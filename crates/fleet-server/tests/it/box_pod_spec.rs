//! The pod and home PVC manifests the box manager sends to Kubernetes, pinned as golden JSON:
//! scheduling, the privileged guest, the audience-bound enrolment token projection, volumes and
//! mounts, and the settings that flow into them.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_server::boxes::spec::{home_pvc, pod};
use fleet_server::boxes::{BoxSpec, BoxesConfig, BoxesSettings};
use serde_json::{Value, json};

const IMAGE: &str = "registry.example/fleet/fleet-box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn config() -> BoxesConfig {
    BoxesConfig::new(BoxesSettings::defaults(IMAGE)).unwrap()
}

fn spec(name: &str, box_id: i64, owner: i64) -> BoxSpec {
    BoxSpec::new(name, box_id, owner).unwrap()
}

fn manifest(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn container_golden() -> Value {
    json!(
          {
            "command": [
              "/sbin/init"
            ],
            "env": [
              {"name": "FLEET_BOXES_IMAGE", "value": IMAGE}
            ],
            "image": "registry.example/fleet/fleet-box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "name": "box",
            "resources": {
              "limits": {
                "cpu": "1",
                "memory": "2Gi"
              },
              "requests": {
                "cpu": "1",
                "memory": "2Gi"
              }
            },
            "securityContext": {
              "privileged": true
            },
            "volumeDevices": [
              {
                "devicePath": "/dev/docker-data",
                "name": "docker-data"
              }
            ],
            "volumeMounts": [
              {
                "mountPath": "/run",
                "name": "run"
              },
              {
                "mountPath": "/tmp",
                "name": "tmp"
              },
              {
                "mountPath": "/run/box-enrol",
                "name": "box-enrol",
                "readOnly": true
              },
              {
                "mountPath": "/home/box",
                "name": "home"
              }
            ]
          }
    )
}

fn volumes_golden() -> Value {
    json!(
    [
              {
                "emptyDir": {
                  "medium": "Memory"
                },
                "name": "run"
              },
              {
                "emptyDir": {
                  "medium": "Memory"
                },
                "name": "tmp"
              },
              {
                "name": "box-enrol",
                "projected": {
                  "defaultMode": 292,
                  "sources": [
                    {
                      "serviceAccountToken": {
                        "audience": "fleet-server-enrol",
                        "expirationSeconds": 600,
                        "path": "token"
                      }
                    }
                  ]
                }
              },
              {
                "ephemeral": {
                  "volumeClaimTemplate": {
                    "metadata": {
                      "labels": {
                        "fleet.dev/managed-box": "sbx-7",
                        "fleet.dev/owner": "a6bb133cb1e3638ad7b8a3ff0539668e"
                      }
                    },
                    "spec": {
                      "accessModes": [
                        "ReadWriteOnce"
                      ],
                      "resources": {
                        "requests": {
                          "storage": "15Gi"
                        }
                      },
                      "storageClassName": "fleet-box-scratch",
                      "volumeMode": "Block"
                    }
                  }
                },
                "name": "docker-data"
              },
              {
                "name": "home",
                "persistentVolumeClaim": {
                  "claimName": "home-7"
                }
              }
            ]
        )
}

#[test]
fn the_default_pod_manifest_is_pinned() {
    let want = json!({
      "apiVersion": "v1",
      "kind": "Pod",
      "metadata": {
        "labels": {
          "fleet.dev/managed-box": "sbx-7",
          "fleet.dev/owner": "a6bb133cb1e3638ad7b8a3ff0539668e"
        },
        "name": "sbx-7",
        "namespace": "fleet-boxes"
      },
      "spec": {
        "automountServiceAccountToken": false,
        "containers": [container_golden()],
        "imagePullSecrets": [
          {
            "name": "harbor-registry"
          }
        ],
        "nodeSelector": {
          "fleet.dev/sandbox": "true"
        },
        "restartPolicy": "Never",
        "runtimeClassName": "kata-qemu",
        "serviceAccountName": "fleet-box",
        "terminationGracePeriodSeconds": 60,
        "tolerations": [
          {
            "effect": "NoSchedule",
            "key": "fleet.dev/sandbox",
            "operator": "Equal",
            "value": "true"
          }
        ],
        "volumes": volumes_golden()
      }
    });
    assert_eq!(manifest(&pod(&spec("sbx-7", 7, 42), &config())), want);
}

#[test]
fn the_home_pvc_manifest_is_pinned_and_each_box_of_one_owner_gets_its_own() {
    let want = json!({
      "apiVersion": "v1",
      "kind": "PersistentVolumeClaim",
      "metadata": {
        "labels": {
          "fleet.dev/owner": "a6bb133cb1e3638ad7b8a3ff0539668e"
        },
        "name": "home-7",
        "namespace": "fleet-boxes"
      },
      "spec": {
        "accessModes": [
          "ReadWriteOncePod"
        ],
        "resources": {
          "requests": {
            "storage": "2Gi"
          }
        },
        "storageClassName": "fleet-box-home",
        "volumeMode": "Filesystem"
      }
    });
    assert_eq!(manifest(&home_pvc(&spec("sbx-7", 7, 42), &config())), want);
    let first = manifest(&home_pvc(&spec("sbx-1", 1, 5), &config()));
    let second = manifest(&home_pvc(&spec("sbx-2", 2, 5), &config()));
    assert_eq!(first["metadata"]["name"], "home-1");
    assert_eq!(second["metadata"]["name"], "home-2");
    assert_eq!(first["metadata"]["labels"], second["metadata"]["labels"]);
}

#[test]
fn settings_flow_into_the_pod_and_the_pvc() {
    let mut settings = BoxesSettings::defaults(IMAGE);
    settings.namespace = "other-ns".into();
    settings.service_account = "other-sa".into();
    settings.enrol_audience = "other-aud".into();
    settings.token_expiration_seconds = 900;
    settings.token_path = "/run/enrol/jwt".into();
    settings.home_mount_path = "/home/user".into();
    settings.home_size = "3Gi".into();
    settings.scratch_size = "7Gi".into();
    settings.home_storage_class = "home-class".into();
    settings.scratch_storage_class = "scratch-class".into();
    settings.image_pull_secret = "pull".into();
    settings.termination_grace_seconds = 90;
    let config = BoxesConfig::new(settings).unwrap();
    let pod_json = manifest(&pod(&spec("sbx-7", 7, 42), &config)).to_string();
    for want in [
        "\"namespace\":\"other-ns\"",
        "\"serviceAccountName\":\"other-sa\"",
        "\"audience\":\"other-aud\"",
        "\"expirationSeconds\":900",
        "\"path\":\"jwt\"",
        "\"mountPath\":\"/run/enrol\"",
        "\"mountPath\":\"/home/user\"",
        "\"storage\":\"7Gi\"",
        "\"storageClassName\":\"scratch-class\"",
        "\"imagePullSecrets\":[{\"name\":\"pull\"}]",
        "\"terminationGracePeriodSeconds\":90",
    ] {
        assert!(pod_json.contains(want), "{want}");
    }
    let pvc_json = manifest(&home_pvc(&spec("sbx-7", 7, 42), &config)).to_string();
    for want in [
        "\"namespace\":\"other-ns\"",
        "\"storage\":\"3Gi\"",
        "\"storageClassName\":\"home-class\"",
    ] {
        assert!(pvc_json.contains(want), "{want}");
    }
}

#[test]
fn guest_urls_become_the_container_env() {
    let mut settings = BoxesSettings::defaults(IMAGE);
    settings.server_url = Some("https://fleet.example".into());
    settings.enrol_url = Some("https://fleet-enrol.example".into());
    let pod = manifest(&pod(
        &spec("sbx-7", 7, 42),
        &BoxesConfig::new(settings).unwrap(),
    ));
    assert_eq!(
        pod["spec"]["containers"][0]["env"],
        json!([
            {"name": "FLEET_BOXES_IMAGE", "value": IMAGE},
            {"name": "FLEET_SERVER_URL", "value": "https://fleet.example"},
            {"name": "FLEETD_MANAGED", "value": "1"},
            {"name": "FLEETD_ENROL_URL", "value": "https://fleet-enrol.example"},
        ])
    );
    assert_eq!(
        manifest(&pod_default())["spec"]["containers"][0]["env"],
        json!([{"name": "FLEET_BOXES_IMAGE", "value": IMAGE}])
    );
}

fn pod_default() -> k8s_openapi::api::core::v1::Pod {
    pod(&spec("sbx-7", 7, 42), &config())
}
