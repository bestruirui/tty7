use tty7_ghostty::*;

pub(super) fn point(tag: GhosttyPointTag, x: usize, y: usize) -> GhosttyPoint {
    GhosttyPoint {
        tag,
        value: GhosttyPointValue {
            coordinate: GhosttyPointCoordinate {
                x: x as u16,
                y: y as u32,
            },
        },
    }
}

pub(super) fn offset(terminal: &Terminal) -> usize {
    let bar = terminal.scrollbar().unwrap();
    bar.total.saturating_sub(bar.offset + bar.len) as usize
}

pub(super) fn scroll(terminal: &mut Terminal, lines: i32) {
    let _ = terminal.scroll(GhosttyTerminalScrollViewport {
        tag: GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
        value: GhosttyTerminalScrollViewportValue {
            delta: -(lines as isize),
        },
    });
}

pub(super) fn text_at(terminal: &Terminal, point: GhosttyPoint) -> Option<String> {
    let reference = terminal.grid_ref(point).ok()?;
    let mut cell = 0;
    let mut wide = 0;
    unsafe {
        if ghostty_grid_ref_cell(&reference, &mut cell) != GHOSTTY_SUCCESS {
            return None;
        }
        ghostty_cell_get(
            cell,
            GHOSTTY_CELL_DATA_WIDE,
            (&mut wide as *mut GhosttyCellWide).cast(),
        );
    }
    if wide == GHOSTTY_CELL_WIDE_SPACER_TAIL || wide == GHOSTTY_CELL_WIDE_SPACER_HEAD {
        return Some(String::new());
    }
    let mut codepoints = [0u32; 16];
    let mut len = 0;
    let result = unsafe {
        ghostty_grid_ref_graphemes(
            &reference,
            codepoints.as_mut_ptr(),
            codepoints.len(),
            &mut len,
        )
    };
    let text = if result == GHOSTTY_OUT_OF_SPACE {
        let mut points = vec![0; len];
        if unsafe {
            ghostty_grid_ref_graphemes(&reference, points.as_mut_ptr(), points.len(), &mut len)
        } != GHOSTTY_SUCCESS
        {
            return None;
        }
        points.into_iter().filter_map(char::from_u32).collect()
    } else if result == GHOSTTY_SUCCESS {
        codepoints[..len]
            .iter()
            .copied()
            .filter_map(char::from_u32)
            .collect()
    } else {
        return None;
    };
    Some(text)
}

pub(super) fn line_at(
    terminal: &Terminal,
    col: usize,
    row: usize,
) -> Option<(String, Vec<GhosttyPointCoordinate>, usize)> {
    let (cols, _) = terminal.size().ok()?;
    let click = terminal
        .coordinate(
            point(GHOSTTY_POINT_TAG_VIEWPORT, col, row),
            GHOSTTY_POINT_TAG_SCREEN,
        )
        .ok()?;
    let bar = terminal.scrollbar().ok()?;
    let wraps = |row| -> Option<bool> {
        let reference = terminal
            .grid_ref(point(GHOSTTY_POINT_TAG_SCREEN, 0, row as usize))
            .ok()?;
        let mut raw = 0;
        let mut wrap = false;
        unsafe {
            if ghostty_grid_ref_row(&reference, &mut raw) != GHOSTTY_SUCCESS {
                return None;
            }
            if ghostty_row_get(raw, GHOSTTY_ROW_DATA_WRAP, (&mut wrap as *mut bool).cast())
                != GHOSTTY_SUCCESS
            {
                return None;
            }
        }
        Some(wrap)
    };
    let mut first = click.y;
    while first > 0 && wraps(first - 1)? {
        first -= 1;
    }
    let mut last = click.y;
    while u64::from(last) + 1 < bar.total && wraps(last)? {
        last += 1;
    }
    let (mut text, mut points, mut index) = (String::new(), Vec::new(), 0);
    for y in first..=last {
        for x in 0..cols {
            let value = text_at(
                terminal,
                point(GHOSTTY_POINT_TAG_SCREEN, x as usize, y as usize),
            )?;
            if x == click.x && y == click.y {
                index = points.len();
            }
            let value = if value.is_empty() { " " } else { &value };
            for ch in value.chars() {
                text.push(ch);
                points.push(GhosttyPointCoordinate { x, y });
            }
        }
    }
    Some((text, points, index))
}

pub(super) fn row_runs(
    points: &[GhosttyPointCoordinate],
) -> Vec<(GhosttyPointCoordinate, GhosttyPointCoordinate)> {
    let mut runs: Vec<(GhosttyPointCoordinate, GhosttyPointCoordinate)> = Vec::new();
    for &point in points {
        match runs.last_mut() {
            Some((_, end)) if end.y == point.y => *end = point,
            _ => runs.push((point, point)),
        }
    }
    runs
}
