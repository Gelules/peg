//! Page rendering on a background thread, so the window stays responsive.

use eframe::egui;
use peg_core::render::Pages;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

enum Job {
    /// A new revision of the document; render requests for older ones are dropped.
    Doc(u64, Arc<Pages>),
    Render { generation: u64, page: usize, scale: f32 },
}

pub struct Done {
    pub generation: u64,
    pub page: usize,
    pub scale: f32,
    pub image: egui::ColorImage,
}

pub struct Worker {
    jobs: Sender<Job>,
    done: Receiver<Done>,
    pending: HashSet<(u64, usize, u32)>,
}

impl Worker {
    pub fn new(ctx: egui::Context) -> Self {
        let (jobs, job_rx) = channel();
        let (done_tx, done) = channel();
        std::thread::Builder::new()
            .name("render".into())
            .spawn(move || run(job_rx, done_tx, ctx))
            .expect("cannot start the render thread");
        Worker { jobs, done, pending: HashSet::new() }
    }

    pub fn set_doc(&mut self, generation: u64, pages: Arc<Pages>) {
        self.pending.clear();
        let _ = self.jobs.send(Job::Doc(generation, pages));
    }

    /// Asks for a page at `scale` pixels per point, unless already asked.
    pub fn request(&mut self, generation: u64, page: usize, scale: f32) {
        if self.pending.insert((generation, page, scale.to_bits())) {
            let _ = self.jobs.send(Job::Render { generation, page, scale });
        }
    }

    /// Forgets requests that no longer matter, so that they can be made again later.
    pub fn keep_pending(&mut self, generation: u64, scale: f32) {
        self.pending.retain(|&(g, _, s)| g == generation && s == scale.to_bits());
    }

    pub fn poll(&mut self) -> Vec<Done> {
        let done: Vec<Done> = self.done.try_iter().collect();
        for d in &done {
            self.pending.remove(&(d.generation, d.page, d.scale.to_bits()));
        }
        done
    }
}

fn run(jobs: Receiver<Job>, done: Sender<Done>, ctx: egui::Context) {
    let mut queue: VecDeque<Job> = VecDeque::new();
    loop {
        let doc = loop {
            let job = match queue.pop_front() {
                Some(j) => j,
                None => match jobs.recv() {
                    Ok(j) => j,
                    Err(_) => return,
                },
            };
            if let Job::Doc(generation, pages) = job {
                break (generation, pages);
            }
        };
        let (generation, pages) = doc;
        // The renderer borrows `pages` and caches fonts and images for this revision only.
        let renderer = pages.renderer();
        loop {
            queue.extend(jobs.try_iter());
            if queue.is_empty() {
                match jobs.recv() {
                    Ok(j) => queue.push_back(j),
                    Err(_) => return,
                }
            }
            if queue.iter().any(|j| matches!(j, Job::Doc(..))) {
                break;
            }
            let Some(Job::Render { generation: g, page, scale }) = queue.pop_front() else { continue };
            // Skip requests superseded by a later one for the same page (e.g. while zooming).
            let superseded = queue.iter().any(|j| matches!(j, Job::Render { page: p, .. } if *p == page));
            if g != generation || page >= pages.len() || superseded {
                continue;
            }
            // A renderer panic on one damaged page must not stop the rendering of all others.
            let Ok(img) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| renderer.render(page, scale))) else { continue };
            let image = egui::ColorImage::from_rgba_premultiplied([img.width, img.height], &img.rgba);
            if done.send(Done { generation, page, scale, image }).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}
