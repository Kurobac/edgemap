use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalFeatureReportRequest {
    pub report_id: u8,
    pub size: usize,
}

pub(super) const DS5_PHYSICAL_FEATURE_REPORTS_TO_CACHE: [PhysicalFeatureReportRequest; 2] = [
    PhysicalFeatureReportRequest {
        report_id: 0x05,
        size: 41,
    },
    PhysicalFeatureReportRequest {
        report_id: 0x20,
        size: 64,
    },
];

#[derive(Debug, Default)]
pub struct FeatureReportCache {
    reports: HashMap<u8, Vec<u8>>,
    declared_sizes: HashMap<u8, usize>,
}

impl FeatureReportCache {
    // Feature fields with the same ID contribute to one report, even when
    // separated by other main items. Sizes in the descriptor are in bits.
    pub fn from_descriptor(mut descriptor: &[u8]) -> Option<Self> {
        let mut bits = HashMap::<u8, usize>::new();
        let (mut id, mut size, mut count) = (0u8, 0usize, 0usize);
        let mut globals = Vec::new();
        while let Some((&prefix, rest)) = descriptor.split_first() {
            if prefix == 0xfe {
                // Long item: length, tag, data.
                descriptor = rest.get(2 + usize::from(*rest.first()?)..)?;
                continue;
            }
            let len = [0, 1, 2, 4][usize::from(prefix & 3)];
            let (data, next) = rest.split_at_checked(len)?;
            descriptor = next;
            let mut bytes = [0u8; 4];
            bytes[..len].copy_from_slice(data);
            let value = u32::from_le_bytes(bytes);
            match prefix & 0xfc {
                0x74 => size = value as usize,              // Report Size
                0x84 => id = value.try_into().ok()?,        // Report ID
                0x94 => count = value as usize,             // Report Count
                0xa4 => globals.push((id, size, count)),    // Push
                0xb4 => (id, size, count) = globals.pop()?, // Pop
                0xb0 => {
                    // Feature
                    let total = bits.entry(id).or_default();
                    *total = total.saturating_add(size.saturating_mul(count));
                }
                _ => {}
            }
        }
        let declared_sizes = bits
            .into_iter()
            .map(|(id, n)| (id, n.div_ceil(8) + usize::from(id != 0)))
            .collect();
        Some(Self {
            reports: HashMap::new(),
            declared_sizes,
        })
    }

    pub fn declared_size(&self, report_id: u8) -> Option<usize> {
        self.declared_sizes.get(&report_id).copied()
    }

    pub fn insert(&mut self, report_id: u8, data: Vec<u8>) {
        self.reports.insert(report_id, data);
    }

    pub fn get(&self, report_id: u8) -> Option<&[u8]> {
        self.reports.get(&report_id).map(Vec::as_slice)
    }
}

pub(super) fn report_with_id(report_id: u8, data: &[u8]) -> Vec<u8> {
    if data.first() == Some(&report_id) {
        data.to_vec()
    } else {
        let mut full_data = Vec::with_capacity(data.len() + 1);
        full_data.push(report_id);
        full_data.extend_from_slice(data);
        full_data
    }
}
