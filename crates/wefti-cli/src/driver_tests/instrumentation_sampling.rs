use super::*;
use wefti_host::SystemInfo;

fn darwin_host_counting_probes() -> (Arc<PureHost>, Arc<Mutex<Vec<String>>>) {
    let host = project_host();
    host.set_system(SystemInfo {
        sysname: "Darwin".into(),
        ..host.system()
    })
    .unwrap();
    host.seed_file(
        Path::new("/work/CMakeLists.txt"),
        b"cmake_minimum_required(VERSION 4.5)\nproject(Example NONE)\n",
    )
    .unwrap();
    let probes = Arc::new(Mutex::new(Vec::new()));
    let seen = probes.clone();
    host.set_command_handler(move |_, request, _| {
        seen.lock().unwrap().extend(
            request
                .pipeline
                .iter()
                .map(|command| command.program.to_string()),
        );
        let ninja = request
            .pipeline
            .first()
            .is_some_and(|command| command.program.to_string().ends_with("ninja"));
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(if ninja { 0 } else { 1 })],
            stdout: if ninja {
                b"1.12.0\n".to_vec()
            } else {
                Vec::new()
            },
            ..RunOutput::default()
        })
    })
    .unwrap();
    (host, probes)
}

fn configure(host: &Arc<PureHost>) {
    assert_eq!(
        invoke(host, &["cmake", "-S", ".", "-B", "out", "-G", "Ninja"]),
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
}

fn sampling_probes(probes: &Mutex<Vec<String>>) -> Vec<String> {
    probes
        .lock()
        .unwrap()
        .iter()
        .filter(|program| program.ends_with("vm_stat") || program.ends_with("sysctl"))
        .cloned()
        .collect()
}

#[test]
fn configure_without_instrumentation_queries_spawns_no_sampling_process() {
    let (host, probes) = darwin_host_counting_probes();
    configure(&host);
    assert_eq!(sampling_probes(&probes), Vec::<String>::new());
    configure(&host);
    assert_eq!(sampling_probes(&probes), Vec::<String>::new());
}

#[test]
fn configure_with_a_dynamic_information_query_samples_the_system() {
    let (host, probes) = darwin_host_counting_probes();
    host.seed_file(
        Path::new("/work/out/.cmake/instrumentation/v1/query/dynamic.json"),
        br#"{"version":1,"options":["dynamicSystemInformation"]}"#,
    )
    .unwrap();
    configure(&host);
    assert!(!sampling_probes(&probes).is_empty());
}
