use futures::StreamExt;
use log::debug;
use prometheus::{Counter, Histogram, exponential_buckets, register_histogram, register_counter};
use crate::docker;
use crate::Config;

mod trackers {
    use std::sync::LazyLock;
    use log::debug;
    use prometheus::{Gauge, GaugeVec, register_gauge_vec};
    use crate::docker;

    // Each metric is registered once, as a vector keyed by a label. Trackers only add and remove label values,
    // which cannot fail, unlike registering a separate metric per container that collides when a label value is reused.
    macro_rules! gauge_vec {
        ($ID: ident, $NAME: expr, $HELP: expr, $LABEL: expr) => {
            static $ID: LazyLock<GaugeVec> = LazyLock::new(|| register_gauge_vec!($NAME, $HELP, &[$LABEL]).unwrap());
        };
    }

    gauge_vec!(CPU_USAGE, "docker_container_cpu_used_total", "Accumulated CPU usage of a container, in unspecified units, averaged for all logical CPUs usable by the container.", "name");
    gauge_vec!(CPU_CAPACITY, "docker_container_cpu_capacity_total", "All potential CPU usage available to a container, in unspecified units, averaged for all logical CPUs usable by the container. Start point of measurement is undefined - only relative values should be used in analytics.", "name");
    gauge_vec!(MEMORY_USAGE, "docker_container_memory_used_bytes", "Memory usage of a container.", "name");
    gauge_vec!(MEMORY_ANON, "docker_container_memory_anon_bytes", "Anonymous memory of a container (heap, stacks), excluding the page cache.", "name");
    gauge_vec!(MEMORY_SHMEM, "docker_container_memory_shmem_bytes", "Shared memory of a container (tmpfs, /dev/shm, SysV and POSIX shared memory), not included in the anonymous memory.", "name");
    gauge_vec!(RESTART_COUNT, "docker_container_restart_count", "Number of times the runtime has restarted this container without explicit user action, since the container was last started.", "name");
    gauge_vec!(RUNNING_STATE, "docker_container_running_state", "Whether the container is running (1), restarting (0.5) or stopped (0).", "name");
    gauge_vec!(START_TIME, "docker_container_start_time_seconds", "Timestamp indicating when the container was started. Does not get reset by automatic restarts.", "name");
    gauge_vec!(BYTES_IN, "docker_container_network_in_bytes", "Total bytes received by the container's network interfaces.", "name");
    gauge_vec!(BYTES_OUT, "docker_container_network_out_bytes", "Total bytes sent by the container's network interfaces.", "name");
    gauge_vec!(BYTES_READ, "docker_container_disk_read_bytes", "Total bytes read from disk by a container.", "name");
    gauge_vec!(BYTES_WRITTEN, "docker_container_disk_write_bytes", "Total bytes written to disk by a container.", "name");

    gauge_vec!(VOLUME_SIZE, "docker_volume_size", "Size of a volume in bytes.", "name");
    gauge_vec!(VOLUME_REF_COUNT, "docker_volume_container_count", "The number of containers using a volume.", "name");

    gauge_vec!(IMAGE_CONTAINER_COUNT, "docker_image_container_count", "The number of containers based on an image.", "tag");
    gauge_vec!(IMAGE_SIZE, "docker_image_size", "The size of on an image in bytes.", "tag");

    static CONTAINER_METRICS: [&LazyLock<GaugeVec>; 12] = [&CPU_USAGE, &CPU_CAPACITY, &MEMORY_USAGE, &MEMORY_ANON, &MEMORY_SHMEM, &RESTART_COUNT, &RUNNING_STATE, &START_TIME, &BYTES_IN, &BYTES_OUT, &BYTES_READ, &BYTES_WRITTEN];
    static VOLUME_METRICS: [&LazyLock<GaugeVec>; 2] = [&VOLUME_SIZE, &VOLUME_REF_COUNT];
    static IMAGE_METRICS: [&LazyLock<GaugeVec>; 2] = [&IMAGE_CONTAINER_COUNT, &IMAGE_SIZE];

    fn remove_series(metrics: &[&LazyLock<GaugeVec>], label: &str) {
        for m in metrics {
            m.remove_label_values(&[label]).unwrap_or(());
        }
    }

    /// The label a container's metrics are published under. Trackers are matched on it as well as the ID, so a renamed
    /// container gets a fresh tracker and releases its old name, which a new container may take (e.g. compose recreating a service).
    pub fn container_label(c: &docker::Container) -> &str {
        match c.Names.first() {
            Some(name) if name.trim().len() > 1 => name.trim_start_matches('/'),
            _ => &c.Id[..12]
        }
    }

    /// The label an image's metrics are published under. Tags move between images (e.g. pulling a newer :latest),
    /// so trackers are matched on it as well as the ID.
    pub fn image_label(i: &docker::Image) -> &str {
        i.RepoTags.iter().find(|x| !x.contains("<none>")).unwrap_or(&i.Id)
    }

    pub struct ContainerTracker {
        pub id: String,
        pub label: String,
        cpu_usage: Gauge,
        cpu_capacity: Gauge,
        memory_usage: Gauge,
        memory_anon: Gauge,
        memory_shmem: Gauge,
        restart_count: Gauge,
        running_state: Gauge,
        start_time: Gauge,
        total_bytes_in: Gauge,
        total_bytes_out: Gauge,
        total_bytes_read: Gauge,
        total_bytes_written: Gauge
    }

    impl ContainerTracker {
        pub fn new(c: docker::Container) -> ContainerTracker {
            let label = container_label(&c).to_owned();
            let [cpu_usage, cpu_capacity, memory_usage, memory_anon, memory_shmem, restart_count, running_state, start_time, total_bytes_in, total_bytes_out, total_bytes_read, total_bytes_written] =
                CONTAINER_METRICS.map(|m| m.with_label_values(&[label.as_str()]));

            ContainerTracker {
                id: c.Id,
                label,
                cpu_usage,
                cpu_capacity,
                memory_usage,
                memory_anon,
                memory_shmem,
                restart_count,
                running_state,
                start_time,
                total_bytes_in,
                total_bytes_out,
                total_bytes_read,
                total_bytes_written
            }
        }

        pub async fn update(&self) -> Option<()> {
            let inspect = docker::inspect_container(&self.id).await?;

            self.running_state.set(if inspect.State.Running { 1. } else if inspect.State.Restarting { 0.5 } else { 0. });
            self.restart_count.set(inspect.RestartCount as f64);

            if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&inspect.State.StartedAt) {
                let t = d.timestamp();

                if t > 0 {
                    self.start_time.set(t as f64);
                }
            }

            if !inspect.State.Running {
                self.memory_usage.set(0.);
                self.memory_anon.set(0.);
                self.memory_shmem.set(0.);
                return Some(());
            }

            let stats = docker::get_container_stats(&self.id).await?;
            self.cpu_usage.set(stats.cpu_stats.cpu_usage.total_usage as f64);
            self.cpu_capacity.set(stats.cpu_stats.system_cpu_usage as f64);

            // cgroup v1 reports hierarchical totals with a total_ prefix, cgroup v2 reports plain memory.stat keys
            let mem_stat = |v1: &str, v2: &str| stats.memory_stats.stats.get(v1).or_else(|| stats.memory_stats.stats.get(v2)).copied().unwrap_or_default();

            // The usage and memory.stat values are not read atomically, so inactive_file may exceed usage
            self.memory_usage.set(stats.memory_stats.usage.saturating_sub(mem_stat("total_inactive_file", "inactive_file")) as f64);
            self.memory_anon.set(mem_stat("total_rss", "anon") as f64);
            self.memory_shmem.set(mem_stat("total_shmem", "shmem") as f64);

            self.total_bytes_in.set(stats.networks.iter().map(|kvp| kvp.1.rx_bytes).sum::<u64>() as f64);
            self.total_bytes_out.set(stats.networks.iter().map(|kvp| kvp.1.tx_bytes).sum::<u64>() as f64);

            self.total_bytes_read.set(stats.blkio_stats.io_service_bytes_recursive.iter().filter_map(|s| if s.op.eq_ignore_ascii_case("read") { Some(s.value) } else { None }).sum::<u64>() as f64);
            self.total_bytes_written.set(stats.blkio_stats.io_service_bytes_recursive.iter().filter_map(|s| if s.op.eq_ignore_ascii_case("write") { Some(s.value) } else { None }).sum::<u64>() as f64);

            Some(())
        }
    }

    impl Drop for ContainerTracker {
        fn drop(&mut self) {
            debug!("Dropping container tracker {} ({})", self.id, self.label);
            remove_series(&CONTAINER_METRICS, &self.label);
        }
    }

    pub struct VolumeTracker {
        pub name: String,
        size: Gauge,
        ref_count: Gauge
    }

    impl VolumeTracker {
        pub fn new(v: docker::Volume) -> VolumeTracker {
            let [size, ref_count] = VOLUME_METRICS.map(|m| m.with_label_values(&[v.Name.as_str()]));

            let s = VolumeTracker {
                name: v.Name,
                size,
                ref_count
            };

            Self::update(&s, v.UsageData);
            s
        }

        pub fn update(&self, v: docker::VolumeUsage) {
            self.size.set(v.Size as f64);
            self.ref_count.set(v.RefCount as f64);
        }
    }

    impl Drop for VolumeTracker {
        fn drop(&mut self) {
            debug!("Dropping volume tracker {}", self.name);
            remove_series(&VOLUME_METRICS, &self.name);
        }
    }

    pub struct ImageTracker {
        pub id: String,
        pub label: String,
        container_count: Gauge,
        size: Gauge
    }

    impl ImageTracker {
        pub fn new(i: docker::Image) -> ImageTracker {
            let label = image_label(&i).to_owned();
            let [container_count, size] = IMAGE_METRICS.map(|m| m.with_label_values(&[label.as_str()]));

            let s = ImageTracker {
                id: i.Id,
                label,
                container_count,
                size
            };

            Self::update(&s, i.Containers, i.Size);
            s
        }

        pub fn update(&self, container_count: u32, size: u64) {
            self.container_count.set(container_count as f64);
            self.size.set(size as f64);
        }
    }

    impl Drop for ImageTracker {
        fn drop(&mut self) {
            debug!("Dropping image tracker {} ({})", self.id, self.label);
            remove_series(&IMAGE_METRICS, &self.label);
        }
    }
}

use trackers::*;

// How many containers are queried at once; each takes up to two sequential requests, so this also caps open Docker sockets
const MAX_CONCURRENT_CONTAINER_QUERIES: usize = 8;

pub struct Collector {
    probe_duration: Histogram,
    probe_failures: Counter,
    container_trackers: Vec<ContainerTracker>,
    volume_trackers: Vec<VolumeTracker>,
    image_trackers: Vec<ImageTracker>
}

impl Collector {
    pub fn new() -> Collector {
        let buckets = exponential_buckets(1.0, 2.0, 7).unwrap();
        let probe_duration = register_histogram!("docker_probe_duration_seconds", "How long it takes to query Docker for the complete data set.", buckets).unwrap();
        let probe_failures = register_counter!("docker_probe_failures_total", "The number of times any individual Docker query failed (because of a timeout or other reasons).").unwrap();

        Collector {
            probe_duration,
            probe_failures,
            container_trackers: Vec::new(),
            volume_trackers: Vec::new(),
            image_trackers: Vec::new()
        }
    }

    pub async fn update(&mut self, config: &Config) -> bool {
        let _timer = self.probe_duration.start_timer();

        let res = if config.collect_image_metrics || config.collect_volume_metrics {
            docker::get_data_usage().await.map(|x| (x.Containers, x.Volumes, x.Images))
        } else {
            // List only containers when we're not collecting images or volumes - it's faster
            docker::list_containers().await.map(|x| (x, Vec::new(), Vec::new()))
        };

        match res {
            Some((listed_containers, listed_volumes, listed_images)) => {
                // Dropping stale trackers before adding new ones frees their labels for reuse within the same pass
                self.container_trackers.retain(|tracker| listed_containers.iter().any(|c| tracker.id == c.Id && tracker.label == container_label(c)));

                for c in listed_containers {
                    if !self.container_trackers.iter().any(|tracker| tracker.id == c.Id) {
                        debug!("Adding container tracker {}", c.Id);
                        self.container_trackers.push(ContainerTracker::new(c));
                    }
                }

                // Containers that are removed after the list call, but before the update below, are cleaned up next time
                let failures = futures::stream::iter(self.container_trackers.iter().map(ContainerTracker::update))
                    .buffer_unordered(MAX_CONCURRENT_CONTAINER_QUERIES)
                    .filter(|x| futures::future::ready(x.is_none()))
                    .count()
                    .await;

                if failures > 0 {
                    self.probe_failures.inc_by(failures as f64);
                }

                if config.collect_volume_metrics {
                    self.volume_trackers.retain(|tracker| listed_volumes.iter().any(|v| tracker.name == v.Name));

                    for v in listed_volumes {
                        match self.volume_trackers.iter().find(|tracker| tracker.name == v.Name) {
                            Some(p) => p.update(v.UsageData),
                            _ => {
                                debug!("Adding volume tracker {}", v.Name);
                                self.volume_trackers.push(VolumeTracker::new(v));
                            }
                        }
                    }
                }

                if config.collect_image_metrics {
                    self.image_trackers.retain(|tracker| listed_images.iter().any(|i| tracker.id == i.Id && tracker.label == image_label(i)));

                    for i in listed_images {
                        match self.image_trackers.iter().find(|tracker| tracker.id == i.Id) {
                            Some(p) => p.update(i.Containers, i.Size),
                            _ => {
                                debug!("Adding image tracker {}", i.Id);
                                self.image_trackers.push(ImageTracker::new(i));
                            }
                        }
                    }
                }

                true
            }
            _ => {
                self.probe_failures.inc();
                false
            }
        }
    }
}
