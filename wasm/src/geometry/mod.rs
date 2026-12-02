mod region;
mod shape;

pub(crate) use region::{RegionContour, RegionSegment};
pub(crate) use shape::{
    gerber_data_layers_from_js, gerber_data_layers_into_js, Arcs, Boundary, Circles, GerberData,
    Lines, NmCoords, PathRegions, PathRegionsBuilder, Thermals, TriangleTemplateInstances,
    Triangles, MAX_SAFE_NM_SPAN, PATH_SECTOR_VERTEX_FLOATS,
};
