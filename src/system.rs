//! `kedge system df`, `kedge system prune`, `kedge builder prune`.

use crate::build;
use crate::container::{self, all_states, Config};
use crate::image;
use crate::network;
use crate::store;
use anyhow::{bail, Result};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Disk space used under `p`, counting each inode once.
fn du(p: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let Ok(md) = fs::symlink_metadata(p) else { return 0 };
    if !seen.insert((md.dev(), md.ino())) {
        return 0;
    }
    let mut total = md.blocks() * 512;
    if md.is_dir()
        && let Ok(entries) = fs::read_dir(p)
    {
        for e in entries.flatten() {
            total += du(&e.path(), seen);
        }
    }
    total
}

fn size_of(p: &Path) -> u64 {
    du(p, &mut HashSet::new())
}

fn human(b: u64) -> String {
    store::human_size(b)
}

/// Layers used by containers (their recorded lowers).
fn layers_used_by_containers() -> HashSet<String> {
    let mut used = HashSet::new();
    for st in all_states() {
        if let Ok(cfg) = Config::load(&st.id) {
            used.extend(cfg.lower.iter().filter_map(|l| Some(l.file_name()?.to_string_lossy().into_owned())));
        }
    }
    used
}

fn volumes_in_use() -> HashSet<String> {
    let mut used = HashSet::new();
    for st in all_states() {
        if let Ok(cfg) = Config::load(&st.id) {
            for v in &cfg.volumes {
                if v.host.starts_with(store::volumes_dir())
                    && let Some(n) = v.host.file_name()
                {
                    used.insert(n.to_string_lossy().into_owned());
                }
            }
        }
    }
    used
}

pub fn df() -> Result<i32> {
    let images = image::all_images();
    let ctr_layers = layers_used_by_containers();
    let image_layers: HashSet<String> = images.iter().flat_map(|m| m.layers.iter().cloned()).collect();
    let cache_layers: HashSet<String> = build::cached_layers().into_iter().filter(|l| !image_layers.contains(l)).collect();
    let layer_size = |names: &mut dyn Iterator<Item = &String>| -> u64 {
        let mut seen = HashSet::new();
        names.map(|n| du(&store::layers_dir().join(n), &mut seen)).sum()
    };
    let img_size = layer_size(&mut image_layers.iter());
    let img_reclaim = layer_size(&mut image_layers.iter().filter(|l| !ctr_layers.contains(*l)));
    let active_images = images.iter().filter(|m| !container::image_users(&m.name).is_empty()).count();

    let states = all_states();
    let running = states.iter().filter(|s| s.is_running() || s.is_restarting()).count();
    let mut ctr_size = 0;
    let mut ctr_reclaim = 0;
    for s in &states {
        let sz = size_of(&s.dir().join("upper")) + size_of(&s.dir().join("container.log"));
        ctr_size += sz;
        if !(s.is_running() || s.is_restarting()) {
            ctr_reclaim += sz;
        }
    }

    let used_vols = volumes_in_use();
    let (mut vols, mut vol_size, mut vol_reclaim, mut active_vols) = (0, 0, 0, 0);
    if let Ok(entries) = fs::read_dir(store::volumes_dir()) {
        for e in entries.flatten() {
            vols += 1;
            let sz = size_of(&e.path());
            vol_size += sz;
            if used_vols.contains(&e.file_name().to_string_lossy().into_owned()) {
                active_vols += 1;
            } else {
                vol_reclaim += sz;
            }
        }
    }
    let cache_size = layer_size(&mut cache_layers.iter());

    println!("{:<16}{:>8}{:>9}{:>12}{:>14}", "TYPE", "TOTAL", "ACTIVE", "SIZE", "RECLAIMABLE");
    let row = |t: &str, total: usize, active: usize, size: u64, rec: u64| {
        let pct = if size > 0 { format!(" ({}%)", rec * 100 / size) } else { String::new() };
        println!("{t:<16}{total:>8}{active:>9}{:>12}{:>14}", human(size), format!("{}{pct}", human(rec)));
    };
    row("Images", images.len(), active_images, img_size, img_reclaim);
    row("Containers", states.len(), running, ctr_size, ctr_reclaim);
    row("Local Volumes", vols, active_vols, vol_size, vol_reclaim);
    row("Build Cache", cache_layers.len(), 0, cache_size, cache_size);
    Ok(0)
}

fn confirm(what: &[String]) -> Result<bool> {
    println!("This will remove:");
    for w in what {
        println!("  - {w}");
    }
    if !std::io::stdin().is_terminal() {
        bail!("refusing to prune without confirmation; pass -f / --force");
    }
    print!("Are you sure you want to continue? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

pub fn prune(all: bool, volumes: bool, force: bool) -> Result<i32> {
    let mut what = vec![
        "all stopped containers".to_string(),
        "all networks not used by at least one container".to_string(),
        "all build cache".to_string(),
    ];
    if all {
        what.push("all images without at least one container using them".into());
    }
    if volumes {
        what.push("all volumes not used by at least one container".into());
    }
    if !force && !confirm(&what)? {
        println!("Nothing removed.");
        return Ok(0);
    }
    let before = size_of(&store::root());

    let stopped: Vec<String> = all_states()
        .into_iter()
        .filter(|s| !(s.is_running() || s.is_restarting()))
        .map(|s| s.id)
        .collect();
    if !stopped.is_empty() {
        container::rm(&stopped, true)?;
        println!("Removed {} stopped container(s)", stopped.len());
    }

    let states = all_states();
    let mut nets = 0;
    for n in network::all().into_iter().filter(|n| n.name != network::DEFAULT) {
        if !states.iter().any(|s| s.net == n.name) && network::remove(&n.name).is_ok() {
            nets += 1;
        }
    }
    if nets > 0 {
        println!("Removed {nets} unused network(s)");
    }

    if all {
        let mut n = 0;
        for m in image::all_images() {
            if container::image_users(&m.name).is_empty() && image::remove_quiet(&m.name).is_ok() {
                n += 1;
            }
        }
        if n > 0 {
            println!("Removed {n} unused image(s)");
        }
    }

    if volumes {
        let used = volumes_in_use();
        let mut n = 0;
        if let Ok(entries) = fs::read_dir(store::volumes_dir()) {
            for e in entries.flatten() {
                if !used.contains(&e.file_name().to_string_lossy().into_owned()) && fs::remove_dir_all(e.path()).is_ok() {
                    n += 1;
                }
            }
        }
        if n > 0 {
            println!("Removed {n} unused volume(s)");
        }
    }

    build::prune_cache()?;
    image::gc_layers();
    let after = size_of(&store::root());
    println!("Total reclaimed space: {}", human(before.saturating_sub(after)));
    Ok(0)
}

pub fn builder_prune(force: bool) -> Result<i32> {
    if !force && !confirm(&["all build cache".to_string()])? {
        println!("Nothing removed.");
        return Ok(0);
    }
    let before = size_of(&store::layers_dir());
    build::prune_cache()?;
    image::gc_layers();
    let after = size_of(&store::layers_dir());
    println!("Total reclaimed space: {}", human(before.saturating_sub(after)));
    Ok(0)
}
