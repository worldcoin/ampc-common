//! One field element consists of a power-of-two number of Binius limbs, low half first.
use binius_field::{BinaryField128b as Limb, Field, TowerField};

pub(super) fn multiply(x: &[Limb], y: &[Limb]) -> Vec<Limb> {
    assert_eq!(x.len(), y.len());
    assert!(x.len().is_power_of_two());
    let mut out = vec![Limb::ZERO; x.len()];
    // Three half-width temporaries per level, reused for the three subproducts.
    let mut scratch = vec![Limb::ZERO; 3 * (x.len() - 1)];
    multiply_into(x, y, &mut out, &mut scratch);
    out
}

// At each quadratic extension t² = 1 + s*t, where s generates the
// preceding extension. Thus t*(a + b*t) = b + (a + s*b)*t.
fn add_generator_product(out: &mut [Limb], x: &[Limb]) {
    if x.len() == 1 {
        out[0] += x[0]
            .mul_primitive(Limb::TOWER_LEVEL - 1)
            .expect("valid Binius generator");
        return;
    }
    let half = x.len() / 2;
    let (a, b) = x.split_at(half);
    let (low, high) = out.split_at_mut(half);
    for i in 0..half {
        low[i] += b[i];
        high[i] += a[i];
    }
    add_generator_product(high, b);
}

fn multiply_into(x: &[Limb], y: &[Limb], out: &mut [Limb], scratch: &mut [Limb]) {
    if x.len() == 1 {
        out[0] = x[0] * y[0];
        return;
    }
    let half = x.len() / 2;
    let (a, b) = x.split_at(half);
    let (c, d) = y.split_at(half);
    let (low, high) = out.split_at_mut(half);
    let (a_plus_b, scratch) = scratch.split_at_mut(half);
    let (c_plus_d, scratch) = scratch.split_at_mut(half);
    let (cross, scratch) = scratch.split_at_mut(half);

    for i in 0..half {
        a_plus_b[i] = a[i] + b[i];
        c_plus_d[i] = c[i] + d[i];
    }
    multiply_into(a, c, low, scratch);
    multiply_into(b, d, high, scratch);
    multiply_into(a_plus_b, c_plus_d, cross, scratch);
    for i in 0..half {
        low[i] += high[i]; // ac + bd
        cross[i] += low[i]; // ad + bc
    }
    add_generator_product(cross, high); // ad + bc + s*bd
    high.copy_from_slice(cross);
}
