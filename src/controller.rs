// SPDX-FileCopyrightText: Matias Ezequiel Vara Larsen <mvaralar@redhat.com>
//
// SPDX-License-Identifier: MIT

use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::{ObjectMeta, Patch, PatchParams, PostParams};
use kube::runtime::controller::Action;
use kube::{Api, CustomResource};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::Duration;

use crate::config::Config;
use crate::error::Error;
use crate::trustee;

// --- KubeVirt types (partial, only the fields the operator needs) ---

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    group = "kubevirt.io",
    version = "v1",
    kind = "VirtualMachineInstance",
    namespaced,
    status = "VirtualMachineInstanceStatus"
)]
pub struct VirtualMachineInstanceSpec {
    pub domain: Option<DomainSpec>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct VirtualMachineInstanceStatus {
    pub phase: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct DomainSpec {
    #[serde(rename = "launchSecurity")]
    pub launch_security: Option<LaunchSecurity>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct LaunchSecurity {
    #[serde(rename = "launchDataRef", default)]
    pub launch_data_ref: String,
    pub tdx: Option<Tdx>,
    #[serde(rename = "sevSnp")]
    pub sev_snp: Option<SevSnp>,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct Tdx {}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct SevSnp {}

// The operator only needs the VM's metadata (UID, finalizers, deletion), so
// the spec is left empty; unknown fields are ignored when deserializing.
#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    group = "kubevirt.io",
    version = "v1",
    kind = "VirtualMachine",
    namespaced
)]
pub struct VirtualMachineSpec {}

// --- LaunchData CRD types (VEP #340) ---

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    group = "kubevirt.io",
    version = "v1",
    kind = "LaunchData",
    plural = "launchdatas",
    namespaced
)]
pub struct LaunchDataSpec {
    #[serde(rename = "initData")]
    pub init_data: InitDataSpec,
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema, PartialEq)]
pub struct InitDataSpec {
    #[serde(rename = "mrConfigId", skip_serializing_if = "Option::is_none")]
    pub mr_config_id: Option<String>,
    #[serde(rename = "hostData", skip_serializing_if = "Option::is_none")]
    pub host_data: Option<String>,
    #[serde(rename = "oemStrings")]
    pub oem_strings: Vec<String>,
}

// --- Operator context ---

pub struct Context {
    pub client: kube::Client,
    pub config: Config,
    pub http: reqwest::Client,
}

const FINALIZER: &str = "provisioner-operator.confidentialcontainers.io/cleanup";
const KUBEVIRT_API_VERSION: &str = "kubevirt.io/v1";
const KUBEVIRT_GROUP: &str = "kubevirt.io";
const VIRTUAL_MACHINE_KIND: &str = "VirtualMachine";

/// TEE platform detected from the VMI spec.
#[derive(Debug, PartialEq)]
enum TeePlatform {
    Tdx,
    Snp,
}

/// Extracts the `launchDataRef` value and TEE platform from a VMI.
/// Returns `None` if `launchDataRef` is not set or the VMI is neither TDX nor
/// SNP.
fn extract_launch_data_ref(vmi: &VirtualMachineInstance) -> Option<(String, TeePlatform)> {
    let ls = vmi.spec.domain.as_ref()?.launch_security.as_ref()?;
    if ls.launch_data_ref.is_empty() {
        return None;
    }

    let platform = if ls.tdx.is_some() {
        TeePlatform::Tdx
    } else if ls.sev_snp.is_some() {
        TeePlatform::Snp
    } else {
        return None;
    };

    Some((ls.launch_data_ref.clone(), platform))
}

/// Returns the controller ownerReference of an object when it references a
/// KubeVirt VirtualMachine. Only the controller reference counts: an object
/// has at most one, and it is the one that binds a VMI or a LaunchData to its
/// VirtualMachine.
fn owning_vm(meta: &ObjectMeta) -> Option<&OwnerReference> {
    meta.owner_references
        .as_ref()?
        .iter()
        .find(|r| r.controller == Some(true))
        .filter(|r| {
            r.kind == VIRTUAL_MACHINE_KIND
                && r.api_version.split_once('/').map(|(group, _)| group) == Some(KUBEVIRT_GROUP)
        })
}

/// How an existing LaunchData relates to the VM a VMI belongs to.
#[derive(Debug, PartialEq)]
enum LaunchDataOwnership {
    /// Owned by this VM (same UID): nothing to do, e.g. after a stop/start.
    Matches,
    /// Owned by another VM: a deleted VM with the same name that garbage
    /// collection has not removed yet, or another VM using the same name.
    Mismatch(String),
    /// Not owned by any VM: KubeVirt will not launch a VMI with it, and the
    /// operator cannot rebind it, since KubeVirt rejects adding an owner.
    Unowned,
}

fn launch_data_ownership(launch_data: &LaunchData, vm_uid: &str) -> LaunchDataOwnership {
    match owning_vm(&launch_data.metadata) {
        Some(owner) if owner.uid == vm_uid => LaunchDataOwnership::Matches,
        Some(owner) => LaunchDataOwnership::Mismatch(owner.uid.clone()),
        None => LaunchDataOwnership::Unowned,
    }
}

/// Builds the LaunchData for a VM: named after the VMI's `launchDataRef` and
/// bound to the VM through a controller ownerReference carrying its UID.
/// KubeVirt only launches a VMI whose owning VM has that UID, and garbage
/// collection deletes the LaunchData with the VM. `blockOwnerDeletion` is not
/// set, so no permission on `virtualmachines/finalizers` is needed.
fn build_launch_data(
    launch_data_ref: &str,
    namespace: &str,
    vm_name: &str,
    vm_uid: &str,
    platform: &TeePlatform,
    data: trustee::ProvisionedData,
) -> LaunchData {
    let (mr_config_id, host_data) = match platform {
        TeePlatform::Tdx => (Some(data.mr_config_id), None),
        TeePlatform::Snp => (None, Some(data.hostdata)),
    };

    LaunchData {
        metadata: ObjectMeta {
            name: Some(launch_data_ref.to_string()),
            namespace: Some(namespace.to_string()),
            owner_references: Some(vec![OwnerReference {
                api_version: KUBEVIRT_API_VERSION.to_string(),
                kind: VIRTUAL_MACHINE_KIND.to_string(),
                name: vm_name.to_string(),
                uid: vm_uid.to_string(),
                controller: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        },
        spec: LaunchDataSpec {
            init_data: InitDataSpec {
                mr_config_id,
                host_data,
                oem_strings: data.oem_strings,
            },
        },
    }
}

// --- VMI reconcile loop: provisioning ---

pub async fn reconcile_vmi(
    vmi: Arc<VirtualMachineInstance>,
    ctx: Arc<Context>,
) -> Result<Action, Error> {
    let name = vmi.metadata.name.as_deref().unwrap_or("");
    let namespace = vmi.metadata.namespace.as_deref().unwrap_or("default");

    // Cleanup is driven by the VM, not the VMI: stopping a VM deletes its VMI,
    // but the provisioning record and the LaunchData must survive so that the
    // VM can reuse them on its next start.
    if vmi.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }

    let Some((launch_data_ref, platform)) = extract_launch_data_ref(&vmi) else {
        return Ok(Action::await_change());
    };

    // KubeVirt rejects launchDataRef on standalone VMIs (VEP #340), so a VMI
    // without an owning VM can only be one created before that check existed.
    let Some(vm_ref) = owning_vm(&vmi.metadata) else {
        tracing::debug!(
            "VMI {}/{} references LaunchData {} but has no owning VirtualMachine, skipping",
            namespace,
            name,
            launch_data_ref
        );
        return Ok(Action::await_change());
    };
    let vm_name = vm_ref.name.clone();
    let vm_uid = vm_ref.uid.clone();

    let launch_data_api: Api<LaunchData> = Api::namespaced(ctx.client.clone(), namespace);
    if let Some(existing) = launch_data_api.get_opt(&launch_data_ref).await? {
        return Ok(existing_launch_data_action(
            &existing,
            &launch_data_ref,
            namespace,
            &vm_name,
            &vm_uid,
        ));
    }

    let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), namespace);
    let Some(vm) = vm_api.get_opt(&vm_name).await? else {
        tracing::debug!("VM {}/{} not found yet, retrying", namespace, vm_name);
        return Ok(Action::requeue(Duration::from_secs(10)));
    };
    // The VMI may still point at a VM that was deleted and recreated with the
    // same name; only provision for the VM the VMI actually belongs to.
    if vm.metadata.uid.as_deref() != Some(vm_uid.as_str())
        || vm.metadata.deletion_timestamp.is_some()
    {
        tracing::debug!(
            "VM {}/{} is being deleted or is not the owner of VMI {}, retrying",
            namespace,
            vm_name,
            name
        );
        return Ok(Action::requeue(Duration::from_secs(10)));
    }

    // Add the finalizer before any external side effect, so that a VM deleted
    // while provisioning is in progress still gets its record cleaned up.
    if !has_finalizer(&vm.metadata) {
        let patch = add_finalizer_patch(&vm.metadata)?;
        if let Some(action) = patch_finalizers(&vm_api, &vm, patch).await? {
            return Ok(action);
        }
    }

    // Re-check after the finalizer patch: a concurrent reconcile may have
    // created the LaunchData in the meantime.
    if let Some(existing) = launch_data_api.get_opt(&launch_data_ref).await? {
        return Ok(existing_launch_data_action(
            &existing,
            &launch_data_ref,
            namespace,
            &vm_name,
            &vm_uid,
        ));
    }

    tracing::info!("Contacting Trustee for VM {}/{}", namespace, vm_name);

    trustee::health_check(&ctx.http, &ctx.config.health_url()).await?;
    let data = trustee::provision(
        &ctx.http,
        &ctx.config.provisioner_url(),
        &ctx.config.kbs_url,
        &vm_name,
        namespace,
    )
    .await?;

    let launch_data = build_launch_data(
        &launch_data_ref,
        namespace,
        &vm_name,
        &vm_uid,
        &platform,
        data,
    );

    match launch_data_api
        .create(&PostParams::default(), &launch_data)
        .await
    {
        Ok(_) => {
            tracing::info!(
                "LaunchData {} created for VM {}/{}",
                launch_data_ref,
                namespace,
                vm_name
            );
            Ok(Action::await_change())
        }
        // Created concurrently: re-evaluate who owns it on the next reconcile.
        Err(kube::Error::Api(err)) if err.code == 409 => {
            tracing::info!(
                "LaunchData {} was created concurrently, re-checking",
                launch_data_ref
            );
            Ok(Action::requeue(Duration::from_secs(5)))
        }
        Err(e) => Err(e.into()),
    }
}

/// Decides what to do when the referenced LaunchData already exists. The
/// operator never modifies an existing LaunchData: KubeVirt makes its spec and
/// its owner immutable. When it cannot be used, the operator requeues, since
/// the deletion of a LaunchData does not trigger a VMI reconcile.
fn existing_launch_data_action(
    existing: &LaunchData,
    launch_data_ref: &str,
    namespace: &str,
    vm_name: &str,
    vm_uid: &str,
) -> Action {
    match launch_data_ownership(existing, vm_uid) {
        LaunchDataOwnership::Matches => {
            tracing::debug!(
                "LaunchData {} already exists for VM {}/{}",
                launch_data_ref,
                namespace,
                vm_name
            );
            Action::await_change()
        }
        LaunchDataOwnership::Mismatch(owner_uid) => {
            tracing::info!(
                "LaunchData {}/{} is owned by another VirtualMachine (uid {}), not by VM {} \
                 (uid {}): either a deleted VM with the same name that garbage collection has \
                 not removed yet, or another VM using the same launchDataRef. Waiting.",
                namespace,
                launch_data_ref,
                owner_uid,
                vm_name,
                vm_uid
            );
            Action::requeue(Duration::from_secs(30))
        }
        LaunchDataOwnership::Unowned => {
            tracing::warn!(
                "LaunchData {}/{} is not owned by a VirtualMachine. KubeVirt will not launch \
                 VM {} with it and it cannot be rebound; delete it so it can be provisioned again.",
                namespace,
                launch_data_ref,
                vm_name
            );
            Action::requeue(Duration::from_secs(60))
        }
    }
}

pub fn error_policy_vmi(
    _vmi: Arc<VirtualMachineInstance>,
    error: &Error,
    _ctx: Arc<Context>,
) -> Action {
    tracing::error!("Error reconciling VMI: {}", error);
    Action::requeue(Duration::from_secs(30))
}

// --- VM reconcile loop: cleanup ---

pub async fn reconcile_vm(vm: Arc<VirtualMachine>, ctx: Arc<Context>) -> Result<Action, Error> {
    if vm.metadata.deletion_timestamp.is_none() || !has_finalizer(&vm.metadata) {
        return Ok(Action::await_change());
    }

    let name = vm.metadata.name.as_deref().unwrap_or("");
    let namespace = vm.metadata.namespace.as_deref().unwrap_or("default");

    tracing::info!("VM {}/{} deleted, notifying Trustee", namespace, name);
    trustee::cleanup(&ctx.http, &ctx.config.provisioner_url(), name, namespace).await?;

    // The LaunchData is garbage-collected by Kubernetes via its ownerReference
    // to the VM once the VM is gone.

    let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), namespace);
    let Some(patch) = remove_finalizer_patch(&vm.metadata)? else {
        return Ok(Action::await_change());
    };
    if let Some(action) = patch_finalizers(&vm_api, &vm, patch).await? {
        return Ok(action);
    }

    tracing::info!(
        "Finalizer removed, VM {}/{} can be deleted",
        namespace,
        name
    );
    Ok(Action::await_change())
}

pub fn error_policy_vm(_vm: Arc<VirtualMachine>, error: &Error, _ctx: Arc<Context>) -> Action {
    tracing::error!("Error reconciling VM: {}", error);
    Action::requeue(Duration::from_secs(30))
}

// --- Finalizer management ---

fn has_finalizer(meta: &ObjectMeta) -> bool {
    meta.finalizers
        .as_ref()
        .is_some_and(|f| f.iter().any(|s| s == FINALIZER))
}

// The finalizer patches are JSON patches guarded by `test` operations, as in
// kube-runtime's finalizer helper. A `test` only fails if the finalizer list
// itself changed since the VM was read. A resourceVersion precondition would
// fail on any update to the VM, and virt-controller updates a VM repeatedly
// right after it is created and while it is being deleted.

/// JSON patch that appends the operator's finalizer and keeps the existing
/// ones. It fails if the list changed in the meantime, since Kubernetes does
/// not deduplicate finalizers.
fn add_finalizer_patch(meta: &ObjectMeta) -> Result<json_patch::Patch, Error> {
    let operations = match meta.finalizers.as_deref() {
        None | Some([]) => serde_json::json!([
            { "op": "test", "path": "/metadata/finalizers", "value": null },
            { "op": "add", "path": "/metadata/finalizers", "value": [FINALIZER] },
        ]),
        Some(finalizers) => serde_json::json!([
            { "op": "test", "path": "/metadata/finalizers", "value": finalizers },
            { "op": "add", "path": "/metadata/finalizers/-", "value": FINALIZER },
        ]),
    };
    Ok(serde_json::from_value(operations)?)
}

/// JSON patch that removes only the operator's finalizer, or `None` if the VM
/// does not have it. The `test` makes it fail instead of removing another
/// controller's finalizer if the list shifted, e.g. because KubeVirt removed
/// its own finalizer at the same time.
fn remove_finalizer_patch(meta: &ObjectMeta) -> Result<Option<json_patch::Patch>, Error> {
    let Some(index) = meta
        .finalizers
        .iter()
        .flatten()
        .position(|s| s == FINALIZER)
    else {
        return Ok(None);
    };
    let path = format!("/metadata/finalizers/{}", index);
    Ok(Some(serde_json::from_value(serde_json::json!([
        { "op": "test", "path": path, "value": FINALIZER },
        { "op": "remove", "path": path },
    ]))?))
}

/// Applies a finalizer patch to the VM. Returns `Some(action)` when the patch
/// was rejected because the finalizer list or the VM changed concurrently: the
/// reconcile is then retried shortly instead of being reported as an error.
async fn patch_finalizers(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    patch: json_patch::Patch,
) -> Result<Option<Action>, Error> {
    let name = vm.metadata.name.as_deref().unwrap_or("");
    match api
        .patch(name, &PatchParams::default(), &Patch::Json::<()>(patch))
        .await
    {
        Ok(_) => Ok(None),
        // 422: a `test` operation failed. 409: the VM changed while the patch
        // was being applied.
        Err(kube::Error::Api(err)) if err.code == 409 || err.code == 422 => {
            tracing::info!(
                "Finalizers of VM {} changed concurrently, retrying: {}",
                name,
                err.message
            );
            Ok(Some(Action::requeue(Duration::from_secs(1))))
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM_UID: &str = "6f1c2a3e-8b4d-4e5f-9a0b-1c2d3e4f5a6b";
    const OTHER_VM_UID: &str = "2b7e9d41-0c3f-4a6e-b8d2-5f1a7c9e3d0b";

    fn vm_owner_ref(uid: &str) -> OwnerReference {
        OwnerReference {
            api_version: KUBEVIRT_API_VERSION.to_string(),
            kind: VIRTUAL_MACHINE_KIND.to_string(),
            name: "my-vm".to_string(),
            uid: uid.to_string(),
            controller: Some(true),
            ..Default::default()
        }
    }

    fn vmi_from_json(launch_security: serde_json::Value) -> VirtualMachineInstance {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "kubevirt.io/v1",
            "kind": "VirtualMachineInstance",
            "metadata": { "name": "my-vm", "namespace": "default" },
            "spec": { "domain": { "launchSecurity": launch_security } },
        }))
        .unwrap()
    }

    fn launch_data_with_owners(owners: Option<Vec<OwnerReference>>) -> LaunchData {
        LaunchData {
            metadata: ObjectMeta {
                name: Some("my-vm-launchdata".to_string()),
                owner_references: owners,
                ..Default::default()
            },
            spec: LaunchDataSpec {
                init_data: InitDataSpec {
                    mr_config_id: Some("digest".to_string()),
                    host_data: None,
                    oem_strings: vec!["oem".to_string()],
                },
            },
        }
    }

    fn meta_with_finalizers(finalizers: Option<Vec<&str>>) -> ObjectMeta {
        ObjectMeta {
            finalizers: finalizers.map(|f| f.into_iter().map(String::from).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn extracts_launch_data_ref_and_platform() {
        let tdx = vmi_from_json(serde_json::json!({ "launchDataRef": "ld", "tdx": {} }));
        assert_eq!(
            extract_launch_data_ref(&tdx),
            Some(("ld".to_string(), TeePlatform::Tdx))
        );

        let snp = vmi_from_json(serde_json::json!({ "launchDataRef": "ld", "sevSnp": {} }));
        assert_eq!(
            extract_launch_data_ref(&snp),
            Some(("ld".to_string(), TeePlatform::Snp))
        );
    }

    #[test]
    fn ignores_vmis_without_launch_data_ref_or_platform() {
        let no_ref = vmi_from_json(serde_json::json!({ "tdx": {} }));
        assert_eq!(extract_launch_data_ref(&no_ref), None);

        let no_platform = vmi_from_json(serde_json::json!({ "launchDataRef": "ld" }));
        assert_eq!(extract_launch_data_ref(&no_platform), None);
    }

    #[test]
    fn owning_vm_requires_a_controller_reference_to_a_kubevirt_vm() {
        let owned = ObjectMeta {
            owner_references: Some(vec![vm_owner_ref(VM_UID)]),
            ..Default::default()
        };
        assert_eq!(owning_vm(&owned).map(|r| r.uid.as_str()), Some(VM_UID));

        let mut not_controller = vm_owner_ref(VM_UID);
        not_controller.controller = None;
        let mut other_kind = vm_owner_ref(VM_UID);
        other_kind.kind = "VirtualMachineInstanceReplicaSet".to_string();
        let mut other_group = vm_owner_ref(VM_UID);
        other_group.api_version = "example.com/v1".to_string();

        for owner in [not_controller, other_kind, other_group] {
            let meta = ObjectMeta {
                owner_references: Some(vec![owner]),
                ..Default::default()
            };
            assert!(owning_vm(&meta).is_none());
        }
        assert!(owning_vm(&ObjectMeta::default()).is_none());
    }

    #[test]
    fn classifies_existing_launch_data_by_owner_uid() {
        let same = launch_data_with_owners(Some(vec![vm_owner_ref(VM_UID)]));
        assert_eq!(
            launch_data_ownership(&same, VM_UID),
            LaunchDataOwnership::Matches
        );

        // A VM deleted and recreated with the same name: same name, other UID.
        let recreated = launch_data_with_owners(Some(vec![vm_owner_ref(OTHER_VM_UID)]));
        assert_eq!(
            launch_data_ownership(&recreated, VM_UID),
            LaunchDataOwnership::Mismatch(OTHER_VM_UID.to_string())
        );

        let orphan = launch_data_with_owners(None);
        assert_eq!(
            launch_data_ownership(&orphan, VM_UID),
            LaunchDataOwnership::Unowned
        );
    }

    fn provisioned() -> trustee::ProvisionedData {
        trustee::ProvisionedData {
            mr_config_id: "mr".to_string(),
            hostdata: "host".to_string(),
            oem_strings: vec!["oem".to_string()],
        }
    }

    #[test]
    fn builds_launch_data_owned_by_the_vm() {
        let ld = build_launch_data(
            "ld",
            "default",
            "my-vm",
            VM_UID,
            &TeePlatform::Tdx,
            provisioned(),
        );

        assert_eq!(ld.metadata.name.as_deref(), Some("ld"));
        assert_eq!(ld.metadata.namespace.as_deref(), Some("default"));
        assert_eq!(
            ld.metadata.owner_references,
            Some(vec![vm_owner_ref(VM_UID)])
        );
        assert_eq!(
            launch_data_ownership(&ld, VM_UID),
            LaunchDataOwnership::Matches
        );
    }

    #[test]
    fn builds_launch_data_with_the_platform_digest_only() {
        let tdx = build_launch_data(
            "ld",
            "default",
            "my-vm",
            VM_UID,
            &TeePlatform::Tdx,
            provisioned(),
        );
        assert_eq!(tdx.spec.init_data.mr_config_id.as_deref(), Some("mr"));
        assert_eq!(tdx.spec.init_data.host_data, None);

        let snp = build_launch_data(
            "ld",
            "default",
            "my-vm",
            VM_UID,
            &TeePlatform::Snp,
            provisioned(),
        );
        assert_eq!(snp.spec.init_data.mr_config_id, None);
        assert_eq!(snp.spec.init_data.host_data.as_deref(), Some("host"));
        assert_eq!(snp.spec.init_data.oem_strings, vec!["oem".to_string()]);
    }

    #[test]
    fn serializes_launch_data_as_kubevirt_expects() {
        let ld = build_launch_data(
            "ld",
            "default",
            "my-vm",
            VM_UID,
            &TeePlatform::Tdx,
            provisioned(),
        );
        let json = serde_json::to_value(&ld).unwrap();

        assert_eq!(json["apiVersion"], "kubevirt.io/v1");
        assert_eq!(json["kind"], "LaunchData");
        assert_eq!(json["spec"]["initData"]["mrConfigId"], "mr");
        assert!(json["spec"]["initData"].get("hostData").is_none());
        assert_eq!(json["metadata"]["ownerReferences"][0]["controller"], true);
    }

    #[test]
    fn uses_the_resource_names_kubevirt_registers() {
        use kube::Resource;

        // Must match KubeVirt's ResourceLaunchDataPlural, or every request
        // for LaunchData would hit a non-existent resource.
        assert_eq!(LaunchData::plural(&()), "launchdatas");
        assert_eq!(LaunchData::group(&()), KUBEVIRT_GROUP);
        assert_eq!(VirtualMachine::plural(&()), "virtualmachines");
    }

    #[test]
    fn adds_the_finalizer_when_the_vm_has_none() {
        // The `test` against null is what kube-runtime does for an object with
        // no finalizers; the API server treats a missing list as null.
        let patch = add_finalizer_patch(&meta_with_finalizers(None)).unwrap();
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            serde_json::json!([
                { "op": "test", "path": "/metadata/finalizers", "value": null },
                { "op": "add", "path": "/metadata/finalizers", "value": [FINALIZER] },
            ])
        );
    }

    /// Applies a finalizer patch to a VM whose finalizers are `finalizers`.
    fn apply_to(
        finalizers: Vec<&str>,
        patch: &json_patch::Patch,
    ) -> Result<serde_json::Value, json_patch::PatchError> {
        let mut doc = serde_json::json!({ "metadata": { "finalizers": finalizers } });
        json_patch::patch(&mut doc, &patch.0)?;
        Ok(doc["metadata"]["finalizers"].clone())
    }

    #[test]
    fn adding_the_finalizer_keeps_existing_ones() {
        let patch =
            add_finalizer_patch(&meta_with_finalizers(Some(vec!["kubevirt.io/other"]))).unwrap();

        assert_eq!(
            apply_to(vec!["kubevirt.io/other"], &patch).unwrap(),
            serde_json::json!(["kubevirt.io/other", FINALIZER])
        );
    }

    #[test]
    fn adding_the_finalizer_fails_if_the_list_changed() {
        let patch =
            add_finalizer_patch(&meta_with_finalizers(Some(vec!["kubevirt.io/other"]))).unwrap();

        assert!(apply_to(vec!["kubevirt.io/other", "kubevirt.io/new"], &patch).is_err());
    }

    #[test]
    fn removing_the_finalizer_keeps_the_others() {
        let patch = remove_finalizer_patch(&meta_with_finalizers(Some(vec![
            "kubevirt.io/other",
            FINALIZER,
        ])))
        .unwrap()
        .unwrap();

        assert_eq!(
            apply_to(vec!["kubevirt.io/other", FINALIZER], &patch).unwrap(),
            serde_json::json!(["kubevirt.io/other"])
        );
    }

    #[test]
    fn removing_the_finalizer_fails_instead_of_removing_another_one() {
        // Built while the operator's finalizer was at index 1.
        let patch = remove_finalizer_patch(&meta_with_finalizers(Some(vec![
            "kubevirt.io/other",
            FINALIZER,
        ])))
        .unwrap()
        .unwrap();

        // KubeVirt removed its finalizer in the meantime: index 1 is gone.
        assert!(apply_to(vec![FINALIZER], &patch).is_err());
        // Another finalizer was inserted before it: index 1 is someone else's.
        assert!(
            apply_to(
                vec!["kubevirt.io/new", "kubevirt.io/other", FINALIZER],
                &patch
            )
            .is_err()
        );
    }

    #[test]
    fn does_not_patch_a_vm_without_the_finalizer() {
        assert!(
            remove_finalizer_patch(&meta_with_finalizers(None))
                .unwrap()
                .is_none()
        );
        assert!(
            remove_finalizer_patch(&meta_with_finalizers(Some(vec!["kubevirt.io/other"])))
                .unwrap()
                .is_none()
        );
        assert!(has_finalizer(&meta_with_finalizers(Some(vec![FINALIZER]))));
        assert!(!has_finalizer(&meta_with_finalizers(Some(vec![
            "kubevirt.io/other"
        ]))));
    }
}
