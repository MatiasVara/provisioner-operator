mod config;
mod controller;
mod error;
mod trustee;

// SPDX-FileCopyrightText: Matias Ezequiel Vara Larsen <mvaralar@redhat.com>
//
// SPDX-License-Identifier: MIT

use std::fmt::Debug;
use std::sync::Arc;

use futures::StreamExt;
use kube::runtime::Controller;
use kube::runtime::controller::Error as ControllerError;
use kube::runtime::watcher::Config as WatchConfig;

use config::Config;
use controller::{
    Context, VirtualMachine, VirtualMachineInstance, error_policy_vm, error_policy_vmi,
    reconcile_vm, reconcile_vmi,
};

/// Logs the outcome of a reconcile reported by a controller's result stream.
fn log_result<T, R: Debug, Q: Debug>(kind: &str, result: Result<T, ControllerError<R, Q>>) {
    match result {
        Ok(_) => {}
        // Already logged by the controller's error_policy, which also decides
        // when to retry; logging it here as well would report it twice.
        Err(ControllerError::ReconcilerFailed(..)) => {}
        // The object was deleted before its reconcile ran, which is expected.
        Err(ControllerError::ObjectNotFound(obj)) => {
            tracing::debug!("{} {} no longer exists (already deleted)", kind, obj);
        }
        Err(e) => tracing::error!("{} controller error: {:?}", kind, e),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let config = Config::from_env();
    let client = kube::Client::try_default().await?;
    let http = reqwest::Client::new();

    let vmis: kube::Api<VirtualMachineInstance> =
        kube::Api::namespaced(client.clone(), &config.namespace);
    let vms: kube::Api<VirtualMachine> = kube::Api::namespaced(client.clone(), &config.namespace);

    let ctx = Arc::new(Context {
        client,
        config,
        http,
    });

    // VMIs drive provisioning: a VMI that references a LaunchData gets one
    // created for its VM.
    let vmi_controller = Controller::new(vmis, WatchConfig::default())
        .run(reconcile_vmi, error_policy_vmi, ctx.clone())
        .for_each(|result| async move { log_result("VMI", result) });

    // VMs drive cleanup: deleting a VM revokes its provisioning record.
    // Stopping a VM only deletes its VMI, so nothing is cleaned up.
    let vm_controller = Controller::new(vms, WatchConfig::default())
        .run(reconcile_vm, error_policy_vm, ctx)
        .for_each(|result| async move { log_result("VM", result) });

    tokio::join!(vmi_controller, vm_controller);

    Ok(())
}
