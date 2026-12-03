pub(super) fn pack(data: &[u8], width: i32, height: i32, stride: i32) -> Option<Vec<u8>> {
    let row = usize::try_from(width).ok()?.checked_mul(4)?;
    let height = usize::try_from(height).ok()?;
    let stride = usize::try_from(stride).ok()?;
    if row == 0 || stride < row {
        return None;
    }
    // ImageReader may omit the padding after the last row.
    let end = height
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row)?;
    let data = data.get(..end)?;
    if stride == row {
        return Some(data.to_vec());
    }
    let mut pixels = Vec::with_capacity(height * row);
    for line in data.chunks(stride) {
        pixels.extend_from_slice(&line[..row]);
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_plane_needs_only_the_visible_bytes_of_the_last_row() {
        let plane = [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8];
        assert_eq!(pack(&plane, 1, 2, 8).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(pack(&plane[..11], 1, 2, 8), None);
        assert_eq!(pack(&plane, 2, 1, 4), None);
    }
}
