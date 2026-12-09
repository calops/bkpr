use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PixelBudget {
    pub(super) images: usize,
    pub(super) placements: usize,
}

impl PixelBudget {
    pub(super) const MAX: Self = Self {
        images: geometry::MAX_IMAGES,
        placements: geometry::MAX_PLACEMENTS,
    };

    fn spend(self, cost: Self) -> Option<Self> {
        Some(Self {
            images: self.images.checked_sub(cost.images)?,
            placements: self.placements.checked_sub(cost.placements)?,
        })
    }

    pub(super) fn remaining(self, cost: Self) -> Self {
        Self {
            images: self.images.saturating_sub(cost.images),
            placements: self.placements.saturating_sub(cost.placements),
        }
    }

    fn refund(self, cost: Self) -> Self {
        Self {
            images: self.images + cost.images,
            placements: self.placements + cost.placements,
        }
    }

    fn improved(self, old: Self) -> bool {
        self != old && self.spend(old).is_some()
    }
}

type Projection<'a> = (geometry::Prepared<'a>, PixelBudget);

pub(super) struct Offer<'a> {
    pub(super) index: usize,
    pub(super) view: &'a crate::pixel_view::View,
    screen: Size,
    rect: Rect,
    depth: i32,
    covers: Vec<geometry::Rect>,
    latest: Option<Projection<'a>>,
}

impl<'a> Offer<'a> {
    pub(super) fn new(scene: &Scene<'a>, index: usize, depth: i32) -> Result<Self> {
        let surface = &scene.surfaces[index];
        let SurfaceContent::LivePixels(live) = surface.content else {
            unreachable!("only mounted live pixel views need admission");
        };
        let mut offer = Self {
            index,
            view: live.0,
            screen: scene.size,
            rect: surface.rect,
            depth,
            covers: scene.surfaces[index + 1..]
                .iter()
                .filter(|s| !matches!(s.content, SurfaceContent::CellsWithUnderlay(_)))
                .filter_map(Surface::cell_rect)
                .filter(|&rect| intersects(rect, surface.rect))
                .map(|rect| pixel_bounds(rect, scene.size))
                .collect(),
            latest: None,
        };
        offer.latest = offer.project(surface.frame)?;
        Ok(offer)
    }

    fn clip(
        &self,
        placements: impl IntoIterator<Item = geometry::Projection>,
        mut visible: impl FnMut(geometry::Projection),
    ) -> Result<Option<PixelBudget>> {
        let mut images = HashSet::new();
        let mut count = 0;
        let mut fragments = Vec::new();
        for p in placements {
            let p = position_projection(p, self.rect, self.depth)?;
            // Traverse one tile at a time; the stack holds only siblings along the
            // current clipping path, even if a later overlay hides all fragments.
            fragments.push((p, 0));
            let first = count;
            while let Some((fragment, layer)) = fragments.pop() {
                if let Some(&cover) = self.covers.get(layer) {
                    clip_projection(fragment, cover, self.screen, false, |part| {
                        fragments.push((part, layer + 1));
                    });
                } else {
                    if count == geometry::MAX_PLACEMENTS {
                        return Ok(None);
                    }
                    count += 1;
                    visible(fragment);
                }
            }
            if count != first && images.insert(p.image) && images.len() > geometry::MAX_IMAGES {
                return Ok(None);
            }
        }
        Ok(Some(PixelBudget {
            images: images.len(),
            placements: count,
        }))
    }

    fn project<'b>(&self, frame: &'b Frame) -> Result<Option<Projection<'b>>> {
        let mut local = geometry::prepare(frame, self.rect.size(self.screen))?;
        anyhow::ensure!(
            local
                .placements
                .iter()
                .all(|p| p.z < 0 && p.derived.is_none() && p.cells.is_none()),
            "live pixels must be natural-size below-text placements"
        );
        if self.covers.is_empty() {
            let cost = PixelBudget {
                images: local.original.len(),
                placements: local.placements.len(),
            };
            for p in &mut local.placements {
                *p = position_projection(*p, self.rect, self.depth)?;
            }
            return Ok(Some((local, cost)));
        }
        let mut visible = Vec::new();
        let Some(cost) = self.clip(local.placements, |p| visible.push(p))? else {
            return Ok(None);
        };
        local.placements = visible;
        Ok(Some((local, cost)))
    }

    fn stock(&self) -> Result<Option<PixelBudget>> {
        if !self.view.adaptive() {
            return Ok(self.latest.as_ref().map(|(_, cost)| *cost));
        }
        let fit = self.view.fit();
        if self.covers.is_empty() {
            let (cols, rows) = fit.tile_grid();
            let count = (cols * rows) as usize;
            return Ok(Some(PixelBudget {
                images: count,
                placements: count,
            }));
        }
        self.clip(
            fit.stock_placements().map(|p| geometry::Projection {
                image: ImageKey {
                    id: p.image_id,
                    generation: p.generation,
                },
                derived: None,
                source: geometry::Rect {
                    x: 0,
                    y: 0,
                    width: p.width,
                    height: p.height,
                },
                col: p.col as u32,
                row: p.row as u32,
                offset_x: p.offset_x,
                offset_y: p.offset_y,
                cells: None,
                z: p.z,
                placement_id: 0,
            }),
            |_| {},
        )
    }
}

pub(super) enum Choice<'a> {
    Limit,
    Pending,
    Previous(Projection<'a>),
    Latest(Projection<'a>),
}

pub(super) fn all_fit(offers: &[Offer<'_>], available: PixelBudget) -> bool {
    offers
        .iter()
        .try_fold(available, |left, offer| {
            left.spend(offer.latest.as_ref()?.1)
        })
        .is_some()
}

pub(super) fn select<'a>(
    offers: &mut [Offer<'a>],
    prior: &'a [Option<Frame>],
    mut left: PixelBudget,
) -> Result<Vec<(Choice<'a>, Option<PixelBudget>)>> {
    if prior.is_empty() {
        let mut choices = Vec::with_capacity(offers.len());
        for offer in offers.iter_mut() {
            let latest = offer.latest.take().expect("all current views fit");
            left = left.remaining(latest.1);
            choices.push((Choice::Latest(latest), offer.view.pressure()));
        }
        for (offer, (_, pressure)) in offers.iter().zip(&mut choices) {
            if !offer.view.adaptive() && pressure.is_some_and(|prior| left.improved(prior)) {
                *pressure = None;
            }
        }
        return Ok(choices);
    }

    let mut reservations = Vec::with_capacity(offers.len());
    for offer in offers.iter() {
        let reserve = offer.stock()?.and_then(|stock| {
            left = left.spend(stock)?;
            Some((stock, stock))
        });
        reservations.push(reserve);
    }

    let mut choices = Vec::with_capacity(offers.len());
    // Reserve all stock floors before allowing adaptive growth. Within that set
    // keep the actual prior submissions ahead of any new adaptive excess.
    for ((offer, frame), reserved) in offers.iter_mut().zip(prior).zip(&mut reservations) {
        let Some((stock, charged)) = reserved else {
            choices.push((Choice::Limit, offer.view.pressure()));
            continue;
        };
        let choice = if let Some(latest) = &offer.latest
            && let Some(unspent) = stock.spend(latest.1)
        {
            left = left.refund(unspent);
            *charged = latest.1;
            Choice::Latest(offer.latest.take().expect("fit checked"))
        } else if let Some(frame) = frame
            && let Some(previous) = offer.project(frame)?
            && let Some(next) = left.refund(*stock).spend(previous.1)
        {
            left = next;
            *charged = previous.1;
            Choice::Previous(previous)
        } else {
            Choice::Pending
        };
        choices.push((choice, offer.view.pressure()));
    }

    for ((offer, slot), reservation) in offers.iter_mut().zip(&mut choices).zip(&mut reservations) {
        let Some((_, charged)) = reservation else {
            continue;
        };
        if let Some(latest) = &offer.latest
            && let Some(next) = left.refund(*charged).spend(latest.1)
        {
            left = next;
            *charged = latest.1;
            slot.0 = Choice::Latest(offer.latest.take().expect("fit checked"));
        }
    }
    // Use final competing usage, not the slack of a partially processed list.
    // Compaction itself restores only this view's stock floor, so cannot change
    // the recovery threshold at unchanged headroom.
    for ((offer, (choice, pressure)), reserved) in offers.iter().zip(&mut choices).zip(reservations)
    {
        match (choice, reserved) {
            (Choice::Latest(_), _)
                if !offer.view.adaptive() && pressure.is_some_and(|prior| left.improved(prior)) =>
            {
                *pressure = None;
            }
            (Choice::Previous(_) | Choice::Pending, Some((stock, charged)))
                if offer.view.adaptive() && pressure.is_none() =>
            {
                *pressure = Some(left.refund(charged).remaining(stock));
            }
            _ => {}
        }
    }
    Ok(choices)
}

pub(super) fn show_limit(canvas: &mut Frame, scene: &Scene<'_>, index: usize, visible: &[Rect]) {
    let mut visible = Cow::Borrowed(visible);
    for upper in &scene.surfaces[index + 1..] {
        if matches!(upper.content, SurfaceContent::Annotation(_))
            && let Some(cover) = upper.cell_rect()
            && visible.iter().any(|&rect| intersects(rect, cover))
        {
            visible = Cow::Owned(visible.iter().flat_map(|&rect| subtract(rect, cover)).collect());
        }
    }
    let Some(rect) = visible.iter().max_by_key(|r| (r.width, r.height)) else { return };
    let text = if rect.width >= 22 {
        "Graphics limit reached"
    } else if rect.width >= 14 {
        "Graphics limit"
    } else {
        "Limit"
    };
    let width = rect.width.min(text.len() as u16);
    let left = rect.x + (rect.width - width) / 2;
    let row = rect.y + rect.height / 2;
    let cells = &mut canvas.rows[usize::from(row)].cells;
    for (cell, byte) in cells[usize::from(left)..usize::from(left + width)].iter_mut().zip(text.bytes()) {
        cell.text.clear();
        cell.text.push(char::from(byte));
    }
}
