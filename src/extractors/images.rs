//! Image extraction from PDF XObject resources.
//!
//! This module provides functionality to extract images from PDF documents,
//! including JPEG pass-through for DCT-encoded images and raw pixel decoding
//! for other image types.
//!
//! Phase 5

use crate::error::{Error, Result};
use crate::extractors::ccitt_bilevel;
use crate::geometry::Rect;
use std::path::Path;

/// Lightweight image metadata without pixel data.
///
/// Returned by `extract_image_metadata()` which reads XObject dictionaries
/// and CTM transforms WITHOUT decompressing image streams. This is ~100x
/// faster than full `extract_images()` for pipeline stages that only need
/// bounding boxes (figure detection, profiling).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ImageMetadata {
    /// Image width in pixels (from XObject dictionary)
    pub width: u32,
    /// Image height in pixels (from XObject dictionary)
    pub height: u32,
    /// Bounding box in PDF user space (from CTM)
    pub bbox: Rect,
}

/// A PDF image with metadata and pixel data.
///
/// Represents an image extracted from a PDF, including dimensions,
/// color space information, and the actual image data (either JPEG
/// or raw pixels).
///
/// # Examples
///
/// ```no_run
/// use pdf_oxide::extractors::images::PdfImage;
/// # fn example(image: PdfImage) -> Result<(), Box<dyn std::error::Error>> {
/// println!("Image size: {}x{}", image.width(), image.height());
/// image.save_as_png("output.png")?;
/// # Ok(())
/// # }
/// ```
/// A PDF image with metadata and pixel data.
///
/// Represents an image extracted from a PDF, including dimensions,
/// color space information, and the actual image data (either JPEG
/// or raw pixels).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PdfImage {
    /// Image width in pixels
    width: u32,
    /// Image height in pixels
    height: u32,
    /// Color space of the image
    color_space: ColorSpace,
    /// Bits per color component (typically 8)
    bits_per_component: u8,
    /// Image data (JPEG or raw pixels)
    #[serde(skip_serializing_if = "ImageData::is_empty")]
    data: ImageData,
    /// Optional bounding box in PDF user space (v0.3.14)
    bbox: Option<Rect>,
    /// Rotation in degrees (v0.3.14)
    rotation_degrees: i32,
    /// Transformation matrix (v0.3.14)
    matrix: [f32; 6],
    /// CCITT decompression parameters (for 1-bit bilevel images)
    #[serde(skip)]
    ccitt_params: Option<crate::decoders::CcittParams>,
    /// 8-bit soft-mask alpha (one byte per pixel, same size as the image) from /SMask, when present.
    #[serde(skip)]
    alpha: Option<Vec<u8>>,
    /// /Matte colour (0..1 per RGB component) the image colours were preblended against, when present.
    #[serde(skip)]
    matte: Option<[f32; 3]>,
}

impl PdfImage {
    /// Create a new PDF image.
    pub fn new(
        width: u32,
        height: u32,
        color_space: ColorSpace,
        bits_per_component: u8,
        data: ImageData,
    ) -> Self {
        Self {
            width,
            height,
            color_space,
            bits_per_component,
            data,
            bbox: None,
            rotation_degrees: 0,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            ccitt_params: None,
            alpha: None,
            matte: None,
        }
    }

    /// Create a new PDF image with spatial metadata (v0.3.14).
    pub fn with_spatial(
        width: u32,
        height: u32,
        color_space: ColorSpace,
        bits_per_component: u8,
        data: ImageData,
        bbox: Rect,
        rotation: i32,
        matrix: [f32; 6],
    ) -> Self {
        Self {
            width,
            height,
            color_space,
            bits_per_component,
            data,
            bbox: Some(bbox),
            rotation_degrees: rotation,
            matrix,
            ccitt_params: None,
            alpha: None,
            matte: None,
        }
    }

    /// Create a new PDF image with a bounding box (v0.3.12, convenience wrapper).
    pub fn with_bbox(
        width: u32,
        height: u32,
        color_space: ColorSpace,
        bits_per_component: u8,
        data: ImageData,
        bbox: Rect,
    ) -> Self {
        Self::with_spatial(
            width,
            height,
            color_space,
            bits_per_component,
            data,
            bbox,
            0,
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        )
    }

    /// Create a new PDF image with CCITT parameters.
    pub fn with_ccitt_params(
        width: u32,
        height: u32,
        color_space: ColorSpace,
        bits_per_component: u8,
        data: ImageData,
        ccitt_params: crate::decoders::CcittParams,
    ) -> Self {
        Self {
            width,
            height,
            color_space,
            bits_per_component,
            data,
            bbox: None,
            rotation_degrees: 0,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            ccitt_params: Some(ccitt_params),
            alpha: None,
            matte: None,
        }
    }

    /// Get the image width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Get the image height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Get the image color space.
    pub fn color_space(&self) -> &ColorSpace {
        &self.color_space
    }

    /// Get bits per component.
    pub fn bits_per_component(&self) -> u8 {
        self.bits_per_component
    }

    /// Get the image data.
    pub fn data(&self) -> &ImageData {
        &self.data
    }

    /// Get the bounding box if available.
    pub fn bbox(&self) -> Option<&Rect> {
        self.bbox.as_ref()
    }

    /// Set the bounding box for this image.
    pub fn set_bbox(&mut self, bbox: Rect) {
        self.bbox = Some(bbox);
    }

    /// Get rotation in degrees.
    pub fn rotation_degrees(&self) -> i32 {
        self.rotation_degrees
    }

    /// Set rotation in degrees.
    pub fn set_rotation_degrees(&mut self, rotation: i32) {
        self.rotation_degrees = rotation;
    }

    /// Get transformation matrix.
    pub fn matrix(&self) -> [f32; 6] {
        self.matrix
    }

    /// Set transformation matrix.
    pub fn set_matrix(&mut self, matrix: [f32; 6]) {
        self.matrix = matrix;
    }

    /// Set CCITT decompression parameters for this image.
    pub fn set_ccitt_params(&mut self, params: crate::decoders::CcittParams) {
        self.ccitt_params = Some(params);
    }

    /// Get CCITT decompression parameters if available.
    pub fn ccitt_params(&self) -> Option<&crate::decoders::CcittParams> {
        self.ccitt_params.as_ref()
    }

    /// Save the image as PNG format.
    ///
    /// For JPEG images, this will decode and re-encode as PNG.
    /// For raw images, this will encode the pixels as PNG.
    ///
    /// # Errors
    ///
    /// Returns an error if the image cannot be encoded or written to disk.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use pdf_oxide::extractors::images::PdfImage;
    /// # fn example(image: PdfImage) -> Result<(), Box<dyn std::error::Error>> {
    /// image.save_as_png("output.png")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn save_as_png(&self, path: impl AsRef<Path>) -> Result<()> {
        match &self.data {
            ImageData::Jpeg(jpeg_data) => {
                // Decode JPEG and re-encode as PNG
                save_jpeg_as_png(jpeg_data, path)
            },
            ImageData::Raw { pixels, format } => {
                // Encode raw pixels as PNG
                save_raw_as_png(pixels, self.width, self.height, *format, path)
            },
        }
    }

    /// Save the image as JPEG format.
    ///
    /// For images already in JPEG format, this writes the data directly.
    /// For raw images, this encodes the pixels as JPEG.
    ///
    /// # Errors
    ///
    /// Returns an error if the image cannot be encoded or written to disk.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use pdf_oxide::extractors::images::PdfImage;
    /// # fn example(image: PdfImage) -> Result<(), Box<dyn std::error::Error>> {
    /// image.save_as_jpeg("output.jpg")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn save_as_jpeg(&self, path: impl AsRef<Path>) -> Result<()> {
        match &self.data {
            ImageData::Jpeg(jpeg_data) => {
                // Write JPEG data directly
                std::fs::write(path, jpeg_data).map_err(Error::from)
            },
            ImageData::Raw { pixels, format } => {
                // Encode raw pixels as JPEG
                save_raw_as_jpeg(pixels, self.width, self.height, *format, path)
            },
        }
    }

    /// Convert image to PNG bytes in memory.
    ///
    /// Returns the PNG-encoded bytes without writing to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the image cannot be encoded.
    pub fn to_png_bytes(&self) -> Result<Vec<u8>> {
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        use image::ImageEncoder;
        use std::io::Cursor;

        let mut buffer = Cursor::new(Vec::new());
        let encoder =
            PngEncoder::new_with_quality(&mut buffer, CompressionType::Fast, FilterType::NoFilter);

        // Encode in the native pixel format to avoid unnecessary RGBA conversion.
        // Only use direct paths when pixel buffer size matches exactly —
        // Indexed/Separation/etc. colorspaces may have fewer bytes than expected.
        match &self.data {
            ImageData::Raw { pixels, format } => {
                let expected_gray = (self.width * self.height) as usize;
                let expected_rgb = expected_gray * 3;

                if *format == PixelFormat::Grayscale
                    && matches!(self.color_space, ColorSpace::DeviceGray | ColorSpace::CalGray)
                    && pixels.len() == expected_gray
                {
                    encoder
                        .write_image(pixels, self.width, self.height, image::ColorType::L8)
                        .map_err(|e| Error::Encode(format!("Failed to encode PNG: {}", e)))?;
                } else if *format == PixelFormat::RGB && pixels.len() == expected_rgb {
                    encoder
                        .write_image(pixels, self.width, self.height, image::ColorType::Rgb8)
                        .map_err(|e| Error::Encode(format!("Failed to encode PNG: {}", e)))?;
                } else {
                    // Indexed, CMYK, Separation, or mismatched buffers — convert via DynamicImage
                    let dynamic_image = self.to_dynamic_image()?;
                    let rgb = dynamic_image.to_rgb8();
                    encoder
                        .write_image(rgb.as_raw(), self.width, self.height, image::ColorType::Rgb8)
                        .map_err(|e| Error::Encode(format!("Failed to encode PNG: {}", e)))?;
                }
            },
            ImageData::Jpeg(_) => {
                // JPEG data — decode then re-encode as PNG
                let dynamic_image = self.to_dynamic_image()?;
                let rgb = dynamic_image.to_rgb8();
                encoder
                    .write_image(rgb.as_raw(), self.width, self.height, image::ColorType::Rgb8)
                    .map_err(|e| Error::Encode(format!("Failed to encode PNG: {}", e)))?;
            },
        }

        Ok(buffer.into_inner())
    }

    /// Convert image to a base64 data URI for embedding in HTML.
    ///
    /// Returns a string like `data:image/png;base64,iVBORw0KGgo...`
    ///
    /// # Errors
    ///
    /// Returns an error if the image cannot be encoded.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use pdf_oxide::extractors::images::PdfImage;
    /// # fn example(image: PdfImage) -> Result<(), Box<dyn std::error::Error>> {
    /// let data_uri = image.to_base64_data_uri()?;
    /// println!("<img src=\"{}\">", data_uri);
    /// # Ok(())
    /// # }
    /// ```
    pub fn to_base64_data_uri(&self) -> Result<String> {
        use base64::{engine::general_purpose::STANDARD, Engine};

        // For JPEG images, use JPEG directly (smaller file size)
        match &self.data {
            ImageData::Jpeg(jpeg_data) => {
                let base64_str = STANDARD.encode(jpeg_data);
                Ok(format!("data:image/jpeg;base64,{}", base64_str))
            },
            ImageData::Raw { .. } => {
                // Convert to PNG for raw images
                let png_bytes = self.to_png_bytes()?;
                let base64_str = STANDARD.encode(&png_bytes);
                Ok(format!("data:image/png;base64,{}", base64_str))
            },
        }
    }

    /// Convert this PDF image to a `DynamicImage` for processing by image crate.
    ///
    /// This enables integration with image processing libraries like OCR engines.
    /// JPEG data is decoded if necessary, and raw pixels are converted to the appropriate format.
    /// Special handling for 1-bit bilevel images (CCITT compressed).
    pub fn to_dynamic_image(&self) -> Result<image::DynamicImage> {
        let img = self.to_dynamic_image_opaque()?;
        match &self.alpha {
            Some(a) if a.len() == (self.width as usize) * (self.height as usize)
                && img.width() == self.width && img.height() == self.height =>
            {
                let mut rgba = img.to_rgba8();
                for (px, &al) in rgba.pixels_mut().zip(a.iter()) {
                    if let Some(m) = self.matte {
                        unmatte_pixel(&mut px.0, al, m);
                    }
                    px.0[3] = al;
                }
                Ok(image::DynamicImage::ImageRgba8(rgba))
            },
            _ => Ok(img),
        }
    }

    /// Soft-mask alpha attached from /SMask, if any.
    pub fn alpha(&self) -> Option<&[u8]> {
        self.alpha.as_deref()
    }

    fn to_dynamic_image_opaque(&self) -> Result<image::DynamicImage> {
        match &self.data {
            ImageData::Jpeg(jpeg_data) => {
                // Decode JPEG data
                image::load_from_memory(jpeg_data)
                    .map_err(|e| Error::Decode(format!("Failed to decode JPEG: {}", e)))
            },
            ImageData::Raw { pixels, format } => {
                // Special handling for 1-bit bilevel images (typically CCITT compressed)
                if self.bits_per_component == 1
                    && matches!(self.color_space, ColorSpace::DeviceGray)
                {
                    // Use CCITT parameters if available, otherwise use defaults
                    let params =
                        self.ccitt_params
                            .clone()
                            .unwrap_or_else(|| crate::decoders::CcittParams {
                                columns: self.width,
                                rows: Some(self.height),
                                ..Default::default()
                            });

                    // Decompress CCITT data using extracted parameters
                    let decompressed = ccitt_bilevel::decompress_ccitt(pixels, &params)?;

                    // Convert 1-bit bilevel to 8-bit grayscale
                    let grayscale =
                        ccitt_bilevel::bilevel_to_grayscale(&decompressed, self.width, self.height);

                    // Create Luma8 image
                    image::ImageBuffer::<image::Luma<u8>, Vec<u8>>::from_raw(
                        self.width,
                        self.height,
                        grayscale,
                    )
                    .ok_or_else(|| Error::Decode("Invalid image dimensions".to_string()))
                    .map(image::DynamicImage::ImageLuma8)
                } else {
                    // Standard pixel format conversion
                    match (format, self.color_space) {
                        (PixelFormat::RGB, ColorSpace::DeviceRGB) => {
                            image::ImageBuffer::<image::Rgb<u8>, Vec<u8>>::from_raw(
                                self.width,
                                self.height,
                                pixels.clone(),
                            )
                            .ok_or_else(|| Error::Decode("Invalid image dimensions".to_string()))
                            .map(image::DynamicImage::ImageRgb8)
                        },
                        (PixelFormat::Grayscale, ColorSpace::DeviceGray) => {
                            image::ImageBuffer::<image::Luma<u8>, Vec<u8>>::from_raw(
                                self.width,
                                self.height,
                                pixels.clone(),
                            )
                            .ok_or_else(|| Error::Decode("Invalid image dimensions".to_string()))
                            .map(image::DynamicImage::ImageLuma8)
                        },
                        // For other combinations, convert to RGB
                        _ => {
                            let rgb_pixels = match format {
                                PixelFormat::Grayscale => {
                                    // Expand grayscale to RGB
                                    pixels.iter().flat_map(|&g| vec![g, g, g]).collect()
                                },
                                PixelFormat::CMYK => {
                                    // Convert CMYK to RGB
                                    cmyk_to_rgb(pixels)
                                },
                                PixelFormat::RGB => pixels.clone(),
                            };
                            image::ImageBuffer::<image::Rgb<u8>, Vec<u8>>::from_raw(
                                self.width,
                                self.height,
                                rgb_pixels,
                            )
                            .ok_or_else(|| Error::Decode("Invalid image dimensions".to_string()))
                            .map(image::DynamicImage::ImageRgb8)
                        },
                    }
                }
            },
        }
    }
}

/// Image data representation.
///
/// Images can be either JPEG-encoded (pass-through from PDF) or
/// raw pixel data that needs encoding.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum ImageData {
    /// JPEG-encoded image data (can be saved directly)
    Jpeg(Vec<u8>),
    /// Raw pixel data that needs encoding
    Raw {
        /// Pixel data (decompressed)
        pixels: Vec<u8>,
        /// Pixel format
        format: PixelFormat,
    },
}

impl ImageData {
    /// Check if image data is empty.
    pub fn is_empty(&self) -> bool {
        match self {
            ImageData::Jpeg(data) => data.is_empty(),
            ImageData::Raw { pixels, .. } => pixels.is_empty(),
        }
    }
}

/// PDF color space types.
///
/// Represents the color space used by an image in a PDF document.
///
/// PDF Spec: ISO 32000-1:2008, Section 8.6 - Color Spaces
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ColorSpace {
    /// Device RGB color space (3 components)
    DeviceRGB,
    /// Device Grayscale color space (1 component)
    DeviceGray,
    /// Device CMYK color space (4 components)
    DeviceCMYK,
    /// Indexed color space (palette-based, 1 component)
    Indexed,
    /// Calibrated grayscale color space (1 component)
    /// PDF Spec: Section 8.6.5.2 - CalGray Color Spaces
    CalGray,
    /// Calibrated RGB color space (3 components)
    /// PDF Spec: Section 8.6.5.3 - CalRGB Color Spaces
    CalRGB,
    /// CIE L*a*b* color space (3 components)
    /// PDF Spec: Section 8.6.5.4 - Lab Color Spaces
    Lab,
    /// ICC profile-based color space (1, 3, or 4 components)
    /// PDF Spec: Section 8.6.5.5 - ICCBased Color Spaces
    ///
    /// The usize parameter specifies the number of color components (from /N entry)
    /// Common values: 1 (Gray), 3 (RGB), 4 (CMYK)
    ICCBased(usize),
    /// Separation color space (1 component - spot color)
    /// PDF Spec: Section 8.6.6.4 - Separation Color Spaces
    Separation,
    /// DeviceN color space (N components - multiple colorants)
    /// PDF Spec: Section 8.6.6.5 - DeviceN Color Spaces
    DeviceN,
    /// Pattern color space (tiling or shading patterns)
    /// PDF Spec: Section 8.7 - Patterns
    Pattern,
}

impl ColorSpace {
    /// Get the number of color components for this color space.
    pub fn components(&self) -> usize {
        match self {
            ColorSpace::DeviceGray => 1,
            ColorSpace::DeviceRGB => 3,
            ColorSpace::DeviceCMYK => 4,
            ColorSpace::Indexed => 1, // Index into palette
            ColorSpace::CalGray => 1,
            ColorSpace::CalRGB => 3,
            ColorSpace::Lab => 3,          // L*, a*, b*
            ColorSpace::ICCBased(n) => *n, // Number of components from ICC profile /N entry
            ColorSpace::Separation => 1,   // Spot color tint
            ColorSpace::DeviceN => 4,      // Variable; default to 4 (CMYK-like)
            ColorSpace::Pattern => 0,      // Pattern doesn't have color components directly
        }
    }
}

/// Pixel format for raw image data.
///
/// Represents the arrangement of color components in raw pixel data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[allow(clippy::upper_case_acronyms)]
pub enum PixelFormat {
    /// RGB format (3 bytes per pixel: R, G, B)
    RGB,
    /// Grayscale format (1 byte per pixel)
    Grayscale,
    /// CMYK format (4 bytes per pixel: C, M, Y, K)
    CMYK,
}

impl PixelFormat {
    /// Get the number of bytes per pixel for this format.
    pub fn bytes_per_pixel(&self) -> usize {
        match self {
            PixelFormat::Grayscale => 1,
            PixelFormat::RGB => 3,
            PixelFormat::CMYK => 4,
        }
    }
}

/// Convert a ColorSpace to a PixelFormat.
///
/// This is used when decoding raw image data to determine the pixel format.
fn color_space_to_pixel_format(color_space: &ColorSpace) -> PixelFormat {
    match color_space {
        ColorSpace::DeviceGray => PixelFormat::Grayscale,
        ColorSpace::DeviceRGB => PixelFormat::RGB,
        ColorSpace::DeviceCMYK => PixelFormat::CMYK,
        ColorSpace::Indexed => PixelFormat::RGB, // Indexed images are converted to RGB
        // Advanced color spaces - map to appropriate pixel formats
        ColorSpace::CalGray => PixelFormat::Grayscale, // Calibrated grayscale
        ColorSpace::CalRGB => PixelFormat::RGB,        // Calibrated RGB
        ColorSpace::Lab => PixelFormat::RGB,           // CIE L*a*b* - convert to RGB
        ColorSpace::ICCBased(n) => match n {
            // ICC profile-based - map by component count
            1 => PixelFormat::Grayscale, // 1 component: Grayscale
            3 => PixelFormat::RGB,       // 3 components: RGB
            4 => PixelFormat::CMYK,      // 4 components: CMYK
            _ => PixelFormat::RGB,       // Fallback to RGB
        },
        ColorSpace::Separation => PixelFormat::Grayscale, // Spot color - single component
        ColorSpace::DeviceN => PixelFormat::CMYK,         // Multiple colorants - treat as CMYK
        ColorSpace::Pattern => PixelFormat::RGB,          // Pattern - rasterize to RGB
    }
}

/// Parse a ColorSpace name from a PDF object.
///
/// Handles both direct name objects (e.g., /DeviceRGB) and
/// array-based color spaces (e.g., [/Indexed ...]).
///
/// # Arguments
///
/// * `obj` - The color space object from the image XObject dictionary
///
/// # Returns
///
/// The parsed ColorSpace, or an error if the color space is unsupported.
pub fn parse_color_space(obj: &crate::object::Object) -> Result<ColorSpace> {
    use crate::object::Object;

    match obj {
        Object::Name(name) => match name.as_str() {
            "DeviceRGB" => Ok(ColorSpace::DeviceRGB),
            "DeviceGray" => Ok(ColorSpace::DeviceGray),
            "DeviceCMYK" => Ok(ColorSpace::DeviceCMYK),
            "Pattern" => Ok(ColorSpace::Pattern),
            other => Err(Error::Image(format!("Unsupported color space: {}", other))),
        },
        Object::Array(arr) if !arr.is_empty() => {
            // Array-based color space (e.g., [/Indexed ..., /CalRGB ..., /ICCBased ...])
            if let Some(name) = arr[0].as_name() {
                match name {
                    "Indexed" => Ok(ColorSpace::Indexed),
                    "CalGray" => Ok(ColorSpace::CalGray),
                    "CalRGB" => Ok(ColorSpace::CalRGB),
                    "Lab" => Ok(ColorSpace::Lab),
                    "ICCBased" => {
                        // ICCBased format: [/ICCBased stream]
                        // The stream dictionary contains /N (number of components)
                        let num_components = if arr.len() > 1 {
                            // Try to extract /N from the stream dictionary
                            if let Some(stream_dict) = arr[1].as_dict() {
                                stream_dict
                                    .get("N")
                                    .and_then(|obj| match obj {
                                        Object::Integer(n) => Some(*n as usize),
                                        _ => None,
                                    })
                                    .unwrap_or_else(|| {
                                        log::debug!("ICCBased stream missing /N entry, defaulting to 3 components");
                                        3
                                    })
                            } else {
                                log::debug!(
                                    "ICCBased array doesn't contain stream dictionary, defaulting to 3 components"
                                );
                                3
                            }
                        } else {
                            log::debug!("ICCBased array too short, defaulting to 3 components");
                            3
                        };
                        log::debug!("ICCBased color space with {} components", num_components);
                        Ok(ColorSpace::ICCBased(num_components))
                    },
                    "Separation" => Ok(ColorSpace::Separation),
                    "DeviceN" => Ok(ColorSpace::DeviceN),
                    "Pattern" => Ok(ColorSpace::Pattern),
                    other => {
                        // Log unsupported color spaces for debugging
                        log::debug!("Unsupported array color space: {}", other);
                        Err(Error::Image(format!("Unsupported array color space: {}", other)))
                    },
                }
            } else {
                Err(Error::Image("Color space array must start with a name".to_string()))
            }
        },
        _ => Err(Error::Image(format!("Invalid color space object: {:?}", obj))),
    }
}

/// Extract an image from an XObject stream.
///
/// This function handles both JPEG-encoded images (DCTDecode filter)
/// and raw pixel images (other filters or no filter).
///
/// For encrypted PDFs, provide the document reference and object reference
/// to enable proper stream decryption before decompression.
///
/// # Arguments
///
/// * `doc` - Optional reference to the PdfDocument (needed for encrypted PDFs)
/// * `xobject` - The XObject stream object
/// * `obj_ref` - Optional object reference (needed for encrypted PDFs)
///
/// # Returns
///
/// A PdfImage with the extracted image data, or an error if extraction fails.
///
/// # Examples
///
/// ```no_run
/// # use pdf_oxide::extractors::images::extract_image_from_xobject;
/// # use pdf_oxide::object::Object;
/// # fn example(xobj: Object) -> Result<(), Box<dyn std::error::Error>> {
/// let image = extract_image_from_xobject(None, &xobj, None)?;
/// println!("Extracted {}x{} image", image.width(), image.height());
/// # Ok(())
/// # }
/// ```
pub fn extract_image_from_xobject(
    doc: Option<&crate::document::PdfDocument>,
    xobject: &crate::object::Object,
    obj_ref: Option<crate::object::ObjectRef>,
) -> Result<PdfImage> {
    use crate::object::Object;

    // XObject must be a stream
    let dict = xobject
        .as_dict()
        .ok_or_else(|| Error::Image("XObject is not a stream".to_string()))?;

    // Verify it's an Image XObject
    let subtype = dict
        .get("Subtype")
        .and_then(|obj| obj.as_name())
        .ok_or_else(|| Error::Image("XObject missing /Subtype".to_string()))?;

    if subtype != "Image" {
        return Err(Error::Image(format!("XObject subtype is not Image: {}", subtype)));
    }

    // Extract image dimensions
    let width = dict
        .get("Width")
        .and_then(|obj| obj.as_integer())
        .ok_or_else(|| Error::Image("Image missing /Width".to_string()))? as u32;

    let height = dict
        .get("Height")
        .and_then(|obj| obj.as_integer())
        .ok_or_else(|| Error::Image("Image missing /Height".to_string()))? as u32;

    // Extract bits per component (default: 8)
    let bits_per_component = dict
        .get("BitsPerComponent")
        .and_then(|obj| obj.as_integer())
        .unwrap_or(8) as u8;

    // Extract color space
    let color_space_obj = dict
        .get("ColorSpace")
        .ok_or_else(|| Error::Image("Image missing /ColorSpace".to_string()))?;
    let color_space = parse_color_space(color_space_obj)?;

    // Check if this is a JPEG image (DCTDecode filter)
    let filter_names = if let Some(filter_obj) = dict.get("Filter") {
        match filter_obj {
            Object::Name(name) => vec![name.clone()],
            Object::Array(filters) => filters
                .iter()
                .filter_map(|f| f.as_name().map(String::from))
                .collect(),
            _ => vec![],
        }
    } else {
        vec![]
    };

    log::debug!("Image filters detected: {:?}", filter_names);

    let has_dct = filter_names.iter().any(|name| name == "DCTDecode");
    let is_jpeg_only = has_dct && filter_names.len() == 1;
    let is_jpeg_chain = has_dct && filter_names.len() > 1;

    // Check for CCITT parameter mismatch (incorrectly labeled as JBIG2Decode)
    let mut ccitt_params_override: Option<crate::decoders::CcittParams> = None;
    if (filter_names.contains(&"JBIG2Decode".to_string())
        || filter_names.contains(&"Jbig2Decode".to_string()))
        && bits_per_component == 1
    {
        // Check if DecodeParms looks like CCITT parameters
        let mut ccitt_params =
            crate::object::extract_ccitt_params_with_width(dict.get("DecodeParms"), Some(width));

        // If we extracted CCITT parameters but rows is missing, use image height
        if let Some(ref mut params) = ccitt_params {
            if params.rows.is_none() {
                params.rows = Some(height);
                log::debug!(
                    "Added image height {} to CCITT parameters (was missing from /DecodeParms)",
                    height
                );
            }
        }

        if let Some(ref params) = ccitt_params {
            log::warn!(
                "PDF incorrectly labeled 1-bit image with JBIG2Decode filter but has CCITT parameters (K={})",
                params.k
            );
            ccitt_params_override = ccitt_params;
        }
    }

    // Extract image data
    let data = if is_jpeg_only {
        // DCTDecode is the sole filter - raw pass-through (stream data is already JPEG)
        match xobject {
            Object::Stream { data, .. } => ImageData::Jpeg(data.to_vec()),
            _ => return Err(Error::Image("XObject is not a stream".to_string())),
        }
    } else if is_jpeg_chain {
        // DCTDecode with other filters (e.g., [FlateDecode, DCTDecode]).
        // The raw stream data still has preceding filters applied (e.g., deflate-compressed).
        // Decode the full chain — DctDecoder is a pass-through, so the result is valid JPEG.
        let decoded = if let (Some(doc), Some(ref_id)) = (doc, obj_ref) {
            doc.decode_stream_with_encryption(xobject, ref_id)?
        } else {
            xobject.decode_stream_data()?
        };
        ImageData::Jpeg(decoded)
    } else if ccitt_params_override.is_some() {
        // Special handling: If we detected CCITT parameters override, extract the raw stream
        // without applying the (incorrect) JBIG2Decode filter
        match xobject {
            Object::Stream { data, .. } => {
                log::debug!("Using raw CCITT data (skipping incorrect JBIG2Decode filter)");
                ImageData::Raw {
                    pixels: data.to_vec(),
                    format: PixelFormat::Grayscale,
                }
            },
            _ => return Err(Error::Image("XObject is not a stream".to_string())),
        }
    } else {
        // Decode stream data normally
        let decoded_data = if let (Some(doc), Some(ref_id)) = (doc, obj_ref) {
            doc.decode_stream_with_encryption(xobject, ref_id)?
        } else {
            xobject.decode_stream_data()?
        };
        let pixel_format = color_space_to_pixel_format(&color_space);
        let pixels = if color_space == ColorSpace::Indexed {
            expand_indexed(color_space_obj, &decoded_data, width, height, bits_per_component, dict.get("Decode"))
                .unwrap_or(decoded_data)
        } else {
            decoded_data
        };
        ImageData::Raw {
            pixels,
            format: pixel_format,
        }
    };

    // Extract CCITT parameters if this is a 1-bit bilevel image
    let mut image = PdfImage::new(width, height, color_space, bits_per_component, data);
    // /SMask resolved and decoded by the caller into a byte string (see PdfDocument image extraction).
    if let Some(Object::String(alpha)) = dict.get("__SMaskData") {
        let mw = dict.get("__SMaskW").and_then(|o| o.as_integer()).unwrap_or(0);
        let mh = dict.get("__SMaskH").and_then(|o| o.as_integer()).unwrap_or(0);
        image.alpha = map_soft_mask(alpha, mw, mh, width, height);
        if let Some(Object::Array(m)) = dict.get("__SMaskMatte") {
            let v: Vec<f32> = m.iter().filter_map(|o| match o {
                Object::Integer(i) => Some(*i as f32),
                Object::Real(r) => Some(*r as f32),
                _ => None,
            }).collect();
            // /Matte is in the parent image's colour space. Gray (1) and RGB (3) mattes are undone exactly after the
            // gray->RGB broadcast; any other matte (e.g. CMYK) cannot be undone here, so alpha is not attached and the
            // image stays opaque rather than carrying preblended colours.
            match (image.color_space, v.len()) {
                (ColorSpace::DeviceGray | ColorSpace::CalGray, 1) => image.matte = Some([v[0], v[0], v[0]]),
                (ColorSpace::DeviceRGB | ColorSpace::CalRGB, 3) => image.matte = Some([v[0], v[1], v[2]]),
                _ => image.alpha = None,
            }
        }
    }

    // Use override parameters if we detected a mismatch
    if let Some(ccitt_params) = ccitt_params_override {
        log::debug!(
            "Using CCITT override parameters: K={}, BlackIs1={}, EndOfLine={}, EncodedByteAlign={}, EndOfBlock={}",
            ccitt_params.k,
            ccitt_params.black_is_1,
            ccitt_params.end_of_line,
            ccitt_params.encoded_byte_align,
            ccitt_params.end_of_block,
        );
        image.set_ccitt_params(ccitt_params);
    } else if bits_per_component == 1 && image.color_space == ColorSpace::DeviceGray {
        // Try to extract CCITT decompression parameters normally
        if let Some(mut ccitt_params) =
            crate::object::extract_ccitt_params_with_width(dict.get("DecodeParms"), Some(width))
        {
            // If rows is missing from /DecodeParms, use image height
            if ccitt_params.rows.is_none() {
                ccitt_params.rows = Some(height);
                log::debug!(
                    "Added image height {} to CCITT parameters (was missing from /DecodeParms)",
                    height
                );
            }

            log::debug!(
                "Extracted CCITT parameters: K={}, BlackIs1={}, EndOfLine={}, EncodedByteAlign={}, EndOfBlock={}, columns={}, rows={:?}",
                ccitt_params.k,
                ccitt_params.black_is_1,
                ccitt_params.end_of_line,
                ccitt_params.encoded_byte_align,
                ccitt_params.end_of_block,
                ccitt_params.columns,
                ccitt_params.rows,
            );
            image.set_ccitt_params(ccitt_params);
        }
    }

    Ok(image)
}

/// Convert CMYK pixel values to RGB.
///
/// Uses the standard CMYK to RGB conversion formula:
/// - R = (1 - C) * (1 - K) * 255
/// - G = (1 - M) * (1 - K) * 255
/// - B = (1 - Y) * (1 - K) * 255
///
/// # Arguments
///
/// * `cmyk` - CMYK pixel data (4 bytes per pixel, values 0-255)
///
/// # Returns
///
/// RGB pixel data (3 bytes per pixel, values 0-255)
///
/// # Examples
///
/// ```
/// use pdf_oxide::extractors::images::cmyk_to_rgb;
///
/// let cmyk = vec![0, 255, 255, 0]; // Cyan=0, Magenta=255, Yellow=255, Key=0
/// let rgb = cmyk_to_rgb(&cmyk);
/// assert_eq!(rgb.len(), 3);
/// ```
pub fn cmyk_to_rgb(cmyk: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((cmyk.len() / 4) * 3);

    for chunk in cmyk.chunks_exact(4) {
        let c = chunk[0] as f32 / 255.0;
        let m = chunk[1] as f32 / 255.0;
        let y = chunk[2] as f32 / 255.0;
        let k = chunk[3] as f32 / 255.0;

        let r = ((1.0 - c) * (1.0 - k) * 255.0) as u8;
        let g = ((1.0 - m) * (1.0 - k) * 255.0) as u8;
        let b = ((1.0 - y) * (1.0 - k) * 255.0) as u8;

        rgb.push(r);
        rgb.push(g);
        rgb.push(b);
    }

    rgb
}

/// Save JPEG data as PNG by decoding and re-encoding.
fn save_jpeg_as_png(jpeg_data: &[u8], path: impl AsRef<Path>) -> Result<()> {
    use image::ImageFormat;

    // Decode JPEG
    let img = image::load_from_memory_with_format(jpeg_data, ImageFormat::Jpeg)
        .map_err(|e| Error::Image(format!("Failed to decode JPEG: {}", e)))?;

    // Save as PNG
    img.save_with_format(path, ImageFormat::Png)
        .map_err(|e| Error::Image(format!("Failed to save PNG: {}", e)))
}

/// Save raw pixel data as PNG.
fn save_raw_as_png(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    path: impl AsRef<Path>,
) -> Result<()> {
    use image::{ImageBuffer, ImageFormat, Luma, Rgb};

    match format {
        PixelFormat::RGB => {
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, pixels.to_vec())
                .ok_or_else(|| Error::Image("Invalid RGB image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Png)
                .map_err(|e| Error::Image(format!("Failed to save PNG: {}", e)))
        },
        PixelFormat::Grayscale => {
            let img = ImageBuffer::<Luma<u8>, _>::from_raw(width, height, pixels.to_vec())
                .ok_or_else(|| Error::Image("Invalid grayscale image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Png)
                .map_err(|e| Error::Image(format!("Failed to save PNG: {}", e)))
        },
        PixelFormat::CMYK => {
            // Convert CMYK to RGB first
            let rgb = cmyk_to_rgb(pixels);
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, rgb)
                .ok_or_else(|| Error::Image("Invalid CMYK image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Png)
                .map_err(|e| Error::Image(format!("Failed to save PNG: {}", e)))
        },
    }
}

/// Save raw pixel data as JPEG.
fn save_raw_as_jpeg(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    path: impl AsRef<Path>,
) -> Result<()> {
    use image::{ImageBuffer, ImageFormat, Luma, Rgb};

    match format {
        PixelFormat::RGB => {
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, pixels.to_vec())
                .ok_or_else(|| Error::Image("Invalid RGB image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Jpeg)
                .map_err(|e| Error::Image(format!("Failed to save JPEG: {}", e)))
        },
        PixelFormat::Grayscale => {
            let img = ImageBuffer::<Luma<u8>, _>::from_raw(width, height, pixels.to_vec())
                .ok_or_else(|| Error::Image("Invalid grayscale image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Jpeg)
                .map_err(|e| Error::Image(format!("Failed to save JPEG: {}", e)))
        },
        PixelFormat::CMYK => {
            // Convert CMYK to RGB first
            let rgb = cmyk_to_rgb(pixels);
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, rgb)
                .ok_or_else(|| Error::Image("Invalid CMYK image dimensions".to_string()))?;

            img.save_with_format(path, ImageFormat::Jpeg)
                .map_err(|e| Error::Image(format!("Failed to save JPEG: {}", e)))
        },
    }
}

/// Expand abbreviated inline image dictionary keys to their full names.
///
/// Per PDF spec (ISO 32000-1:2008 Section 8.9.7), inline images use abbreviated
/// dictionary keys for efficiency. This function converts them to standard names.
pub fn expand_inline_image_dict(
    dict: std::collections::HashMap<String, crate::object::Object>,
) -> std::collections::HashMap<String, crate::object::Object> {
    use std::collections::HashMap;

    let mut expanded = HashMap::new();

    for (key, value) in dict {
        let expanded_key = match key.as_str() {
            "W" => "Width",
            "H" => "Height",
            "CS" => "ColorSpace",
            "BPC" => "BitsPerComponent",
            "F" => "Filter",
            "DP" => "DecodeParms",
            "IM" => "ImageMask",
            "I" => "Interpolate",
            "D" => "Decode",
            "EF" => "EFontFile",
            "Intent" => "Intent",
            _ => &key, // Keep unknown keys as-is
        };

        expanded.insert(expanded_key.to_string(), value);
    }

    expanded
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_color_space_components() {
        assert_eq!(ColorSpace::DeviceGray.components(), 1);
        assert_eq!(ColorSpace::DeviceRGB.components(), 3);
        assert_eq!(ColorSpace::DeviceCMYK.components(), 4);
        assert_eq!(ColorSpace::Indexed.components(), 1);
    }

    #[test]
    fn test_pixel_format_bytes_per_pixel() {
        assert_eq!(PixelFormat::Grayscale.bytes_per_pixel(), 1);
        assert_eq!(PixelFormat::RGB.bytes_per_pixel(), 3);
        assert_eq!(PixelFormat::CMYK.bytes_per_pixel(), 4);
    }

    #[test]
    fn test_color_space_to_pixel_format() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::DeviceGray), PixelFormat::Grayscale);
        assert_eq!(color_space_to_pixel_format(&ColorSpace::DeviceRGB), PixelFormat::RGB);
        assert_eq!(color_space_to_pixel_format(&ColorSpace::DeviceCMYK), PixelFormat::CMYK);
        assert_eq!(color_space_to_pixel_format(&ColorSpace::Indexed), PixelFormat::RGB);
    }

    #[test]
    fn test_cmyk_to_rgb_pure_cyan() {
        // Pure cyan: C=255, M=0, Y=0, K=0
        let cmyk = vec![255, 0, 0, 0];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3);
        assert_eq!(rgb[0], 0); // R = 0
        assert_eq!(rgb[1], 255); // G = 255
        assert_eq!(rgb[2], 255); // B = 255
    }

    #[test]
    fn test_cmyk_to_rgb_pure_magenta() {
        // Pure magenta: C=0, M=255, Y=0, K=0
        let cmyk = vec![0, 255, 0, 0];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3);
        assert_eq!(rgb[0], 255); // R = 255
        assert_eq!(rgb[1], 0); // G = 0
        assert_eq!(rgb[2], 255); // B = 255
    }

    #[test]
    fn test_cmyk_to_rgb_pure_yellow() {
        // Pure yellow: C=0, M=0, Y=255, K=0
        let cmyk = vec![0, 0, 255, 0];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3);
        assert_eq!(rgb[0], 255); // R = 255
        assert_eq!(rgb[1], 255); // G = 255
        assert_eq!(rgb[2], 0); // B = 0
    }

    #[test]
    fn test_cmyk_to_rgb_black() {
        // Black: C=0, M=0, Y=0, K=255
        let cmyk = vec![0, 0, 0, 255];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3);
        assert_eq!(rgb[0], 0); // R = 0
        assert_eq!(rgb[1], 0); // G = 0
        assert_eq!(rgb[2], 0); // B = 0
    }

    #[test]
    fn test_cmyk_to_rgb_white() {
        // White: C=0, M=0, Y=0, K=0
        let cmyk = vec![0, 0, 0, 0];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3);
        assert_eq!(rgb[0], 255); // R = 255
        assert_eq!(rgb[1], 255); // G = 255
        assert_eq!(rgb[2], 255); // B = 255
    }

    #[test]
    fn test_cmyk_to_rgb_multiple_pixels() {
        // Two pixels: cyan and magenta
        let cmyk = vec![255, 0, 0, 0, 0, 255, 0, 0];
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 6);
        // First pixel (cyan)
        assert_eq!(rgb[0], 0);
        assert_eq!(rgb[1], 255);
        assert_eq!(rgb[2], 255);
        // Second pixel (magenta)
        assert_eq!(rgb[3], 255);
        assert_eq!(rgb[4], 0);
        assert_eq!(rgb[5], 255);
    }

    #[test]
    fn test_pdf_image_new() {
        let image = PdfImage::new(
            100,
            200,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels: vec![0; 100 * 200 * 3],
                format: PixelFormat::RGB,
            },
        );

        assert_eq!(image.width(), 100);
        assert_eq!(image.height(), 200);
        assert_eq!(*image.color_space(), ColorSpace::DeviceRGB);
        assert_eq!(image.bits_per_component(), 8);
        assert!(image.bbox().is_none());
    }

    #[test]
    fn test_pdf_image_with_bbox() {
        let bbox = Rect::new(0.0, 0.0, 100.0, 200.0);
        let image = PdfImage::with_bbox(
            100,
            200,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels: vec![0; 100 * 200 * 3],
                format: PixelFormat::RGB,
            },
            bbox,
        );

        assert!(image.bbox().is_some());
        assert_eq!(*image.bbox().unwrap(), bbox);
    }

    #[test]
    fn test_pdf_image_jpeg_data() {
        let jpeg_data = vec![0xFF, 0xD8, 0xFF, 0xE0]; // JPEG header
        let image =
            PdfImage::new(100, 200, ColorSpace::DeviceRGB, 8, ImageData::Jpeg(jpeg_data.clone()));

        match image.data() {
            ImageData::Jpeg(data) => assert_eq!(data, &jpeg_data),
            _ => panic!("Expected JPEG data"),
        }
    }

    #[test]
    fn test_save_raw_rgb_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test.png");

        // Create a 2x2 red image
        let pixels = vec![
            255, 0, 0, // Pixel 1: Red
            255, 0, 0, // Pixel 2: Red
            255, 0, 0, // Pixel 3: Red
            255, 0, 0, // Pixel 4: Red
        ];

        let result = save_raw_as_png(&pixels, 2, 2, PixelFormat::RGB, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_save_raw_grayscale_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test_gray.png");

        // Create a 2x2 grayscale image
        let pixels = vec![0, 128, 192, 255];

        let result = save_raw_as_png(&pixels, 2, 2, PixelFormat::Grayscale, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_save_raw_cmyk_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test_cmyk.png");

        // Create a 1x1 CMYK image (cyan)
        let pixels = vec![255, 0, 0, 0];

        let result = save_raw_as_png(&pixels, 1, 1, PixelFormat::CMYK, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_save_raw_rgb_as_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test.jpg");

        // Create a 2x2 blue image
        let pixels = vec![
            0, 0, 255, // Pixel 1: Blue
            0, 0, 255, // Pixel 2: Blue
            0, 0, 255, // Pixel 3: Blue
            0, 0, 255, // Pixel 4: Blue
        ];

        let result = save_raw_as_jpeg(&pixels, 2, 2, PixelFormat::RGB, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_pdf_image_save_raw_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("image.png");

        // Create a 2x2 green image
        let pixels = vec![
            0, 255, 0, // Green
            0, 255, 0, // Green
            0, 255, 0, // Green
            0, 255, 0, // Green
        ];

        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::RGB,
            },
        );

        let result = image.save_as_png(&output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_pdf_image_save_raw_as_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("image.jpg");

        // Create a 2x2 red image
        let pixels = vec![
            255, 0, 0, // Red
            255, 0, 0, // Red
            255, 0, 0, // Red
            255, 0, 0, // Red
        ];

        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::RGB,
            },
        );

        let result = image.save_as_jpeg(&output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_image_data_clone() {
        let data = ImageData::Jpeg(vec![1, 2, 3]);
        let cloned = data.clone();
        assert_eq!(data, cloned);
    }

    #[test]
    fn test_color_space_clone() {
        let cs = ColorSpace::DeviceRGB;
        let cloned = cs;
        assert_eq!(cs, cloned);
    }

    #[test]
    fn test_parse_color_space_device_rgb() {
        use crate::object::Object;
        let obj = Object::Name("DeviceRGB".to_string());
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::DeviceRGB);
    }

    #[test]
    fn test_parse_color_space_device_gray() {
        use crate::object::Object;
        let obj = Object::Name("DeviceGray".to_string());
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::DeviceGray);
    }

    #[test]
    fn test_parse_color_space_device_cmyk() {
        use crate::object::Object;
        let obj = Object::Name("DeviceCMYK".to_string());
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::DeviceCMYK);
    }

    #[test]
    fn test_parse_color_space_indexed() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("Indexed".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::Indexed);
    }

    #[test]
    fn test_parse_color_space_unsupported() {
        use crate::object::Object;
        let obj = Object::Name("UnsupportedColorSpace".to_string());
        let result = parse_color_space(&obj);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_color_space_invalid() {
        use crate::object::Object;
        let obj = Object::Integer(42);
        let result = parse_color_space(&obj);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_from_xobject_jpeg() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(100));
        dict.insert("Height".to_string(), Object::Integer(200));
        dict.insert("BitsPerComponent".to_string(), Object::Integer(8));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        dict.insert("Filter".to_string(), Object::Name("DCTDecode".to_string()));

        let jpeg_data = vec![0xFF, 0xD8, 0xFF, 0xE0]; // JPEG header
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(jpeg_data.clone()),
        };

        let image = extract_image_from_xobject(None, &xobject, None).unwrap();
        assert_eq!(image.width(), 100);
        assert_eq!(image.height(), 200);
        assert_eq!(*image.color_space(), ColorSpace::DeviceRGB);
        assert_eq!(image.bits_per_component(), 8);

        match image.data() {
            ImageData::Jpeg(data) => assert_eq!(data, &jpeg_data),
            _ => panic!("Expected JPEG data"),
        }
    }

    #[test]
    fn test_extract_image_from_xobject_raw() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(2));
        dict.insert("Height".to_string(), Object::Integer(2));
        dict.insert("BitsPerComponent".to_string(), Object::Integer(8));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        // No filter - raw data

        let raw_data = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]; // 4 pixels RGB
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(raw_data.clone()),
        };

        let image = extract_image_from_xobject(None, &xobject, None).unwrap();
        assert_eq!(image.width(), 2);
        assert_eq!(image.height(), 2);
        assert_eq!(*image.color_space(), ColorSpace::DeviceRGB);

        match image.data() {
            ImageData::Raw { pixels, format } => {
                assert_eq!(pixels, &raw_data);
                assert_eq!(*format, PixelFormat::RGB);
            },
            _ => panic!("Expected raw data"),
        }
    }

    #[test]
    fn test_extract_image_from_xobject_grayscale() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(2));
        dict.insert("Height".to_string(), Object::Integer(2));
        dict.insert("BitsPerComponent".to_string(), Object::Integer(8));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceGray".to_string()));

        let raw_data = vec![0, 128, 192, 255]; // 4 grayscale pixels
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(raw_data.clone()),
        };

        let image = extract_image_from_xobject(None, &xobject, None).unwrap();
        assert_eq!(*image.color_space(), ColorSpace::DeviceGray);

        match image.data() {
            ImageData::Raw { format, .. } => {
                assert_eq!(*format, PixelFormat::Grayscale);
            },
            _ => panic!("Expected raw data"),
        }
    }

    #[test]
    fn test_extract_image_from_xobject_missing_subtype() {
        use crate::object::Object;
        use std::collections::HashMap;

        let dict = HashMap::new();
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![]),
        };

        let result = extract_image_from_xobject(None, &xobject, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_from_xobject_wrong_subtype() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Form".to_string()));

        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![]),
        };

        let result = extract_image_from_xobject(None, &xobject, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_from_xobject_missing_width() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Height".to_string(), Object::Integer(100));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));

        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![]),
        };

        let result = extract_image_from_xobject(None, &xobject, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_from_xobject_jpeg_filter_array() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(50));
        dict.insert("Height".to_string(), Object::Integer(50));
        dict.insert("BitsPerComponent".to_string(), Object::Integer(8));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        dict.insert(
            "Filter".to_string(),
            Object::Array(vec![Object::Name("DCTDecode".to_string())]),
        );

        let jpeg_data = vec![0xFF, 0xD8, 0xFF, 0xE0];
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(jpeg_data.clone()),
        };

        let image = extract_image_from_xobject(None, &xobject, None).unwrap();

        match image.data() {
            ImageData::Jpeg(data) => assert_eq!(data, &jpeg_data),
            _ => panic!("Expected JPEG data"),
        }
    }

    #[test]
    fn test_to_png_bytes_raw_rgb() {
        // Create a 2x2 RGB image
        let raw_data = vec![
            255, 0, 0, // Red
            0, 255, 0, // Green
            0, 0, 255, // Blue
            255, 255, 255, // White
        ];

        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels: raw_data,
                format: PixelFormat::RGB,
            },
        );

        let png_bytes = image.to_png_bytes().unwrap();

        // PNG files start with specific magic bytes
        assert!(png_bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]));
        assert!(!png_bytes.is_empty());
    }

    #[test]
    fn test_to_base64_data_uri_raw() {
        // Create a small 1x1 grayscale image
        let raw_data = vec![128];

        let image = PdfImage::new(
            1,
            1,
            ColorSpace::DeviceGray,
            8,
            ImageData::Raw {
                pixels: raw_data,
                format: PixelFormat::Grayscale,
            },
        );

        let data_uri = image.to_base64_data_uri().unwrap();

        // Should start with PNG data URI prefix
        assert!(data_uri.starts_with("data:image/png;base64,"));
        // Should have base64 content after the prefix
        assert!(data_uri.len() > "data:image/png;base64,".len());
    }

    #[test]
    fn test_to_base64_data_uri_jpeg() {
        // Minimal JPEG header (not a valid image but sufficient for data URI test)
        let jpeg_data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];

        let image =
            PdfImage::new(1, 1, ColorSpace::DeviceRGB, 8, ImageData::Jpeg(jpeg_data.clone()));

        let data_uri = image.to_base64_data_uri().unwrap();

        // Should start with JPEG data URI prefix
        assert!(data_uri.starts_with("data:image/jpeg;base64,"));

        // Verify the base64 decodes back to original data
        use base64::{engine::general_purpose::STANDARD, Engine};
        let base64_part = data_uri.strip_prefix("data:image/jpeg;base64,").unwrap();
        let decoded = STANDARD.decode(base64_part).unwrap();
        assert_eq!(decoded, jpeg_data);
    }

    // === ColorSpace advanced components tests ===

    #[test]
    fn test_color_space_calgray_components() {
        assert_eq!(ColorSpace::CalGray.components(), 1);
    }

    #[test]
    fn test_color_space_calrgb_components() {
        assert_eq!(ColorSpace::CalRGB.components(), 3);
    }

    #[test]
    fn test_color_space_lab_components() {
        assert_eq!(ColorSpace::Lab.components(), 3);
    }

    #[test]
    fn test_color_space_iccbased_components() {
        assert_eq!(ColorSpace::ICCBased(1).components(), 1);
        assert_eq!(ColorSpace::ICCBased(3).components(), 3);
        assert_eq!(ColorSpace::ICCBased(4).components(), 4);
    }

    #[test]
    fn test_color_space_separation_components() {
        assert_eq!(ColorSpace::Separation.components(), 1);
    }

    #[test]
    fn test_color_space_devicen_components() {
        assert_eq!(ColorSpace::DeviceN.components(), 4);
    }

    #[test]
    fn test_color_space_pattern_components() {
        assert_eq!(ColorSpace::Pattern.components(), 0);
    }

    // === color_space_to_pixel_format advanced tests ===

    #[test]
    fn test_color_space_to_pixel_format_calgray() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::CalGray), PixelFormat::Grayscale);
    }

    #[test]
    fn test_color_space_to_pixel_format_calrgb() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::CalRGB), PixelFormat::RGB);
    }

    #[test]
    fn test_color_space_to_pixel_format_lab() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::Lab), PixelFormat::RGB);
    }

    #[test]
    fn test_color_space_to_pixel_format_iccbased_1() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::ICCBased(1)), PixelFormat::Grayscale);
    }

    #[test]
    fn test_color_space_to_pixel_format_iccbased_3() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::ICCBased(3)), PixelFormat::RGB);
    }

    #[test]
    fn test_color_space_to_pixel_format_iccbased_4() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::ICCBased(4)), PixelFormat::CMYK);
    }

    #[test]
    fn test_color_space_to_pixel_format_iccbased_other() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::ICCBased(2)), PixelFormat::RGB);
    }

    #[test]
    fn test_color_space_to_pixel_format_separation() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::Separation), PixelFormat::Grayscale);
    }

    #[test]
    fn test_color_space_to_pixel_format_devicen() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::DeviceN), PixelFormat::CMYK);
    }

    #[test]
    fn test_color_space_to_pixel_format_pattern() {
        assert_eq!(color_space_to_pixel_format(&ColorSpace::Pattern), PixelFormat::RGB);
    }

    // === parse_color_space advanced tests ===

    #[test]
    fn test_parse_color_space_pattern_name() {
        use crate::object::Object;
        let obj = Object::Name("Pattern".to_string());
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::Pattern);
    }

    #[test]
    fn test_parse_color_space_calgray_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("CalGray".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::CalGray);
    }

    #[test]
    fn test_parse_color_space_calrgb_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("CalRGB".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::CalRGB);
    }

    #[test]
    fn test_parse_color_space_lab_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("Lab".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::Lab);
    }

    #[test]
    fn test_parse_color_space_separation_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("Separation".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::Separation);
    }

    #[test]
    fn test_parse_color_space_devicen_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("DeviceN".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::DeviceN);
    }

    #[test]
    fn test_parse_color_space_pattern_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("Pattern".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::Pattern);
    }

    #[test]
    fn test_parse_color_space_iccbased_with_n() {
        use crate::object::Object;
        use std::collections::HashMap;
        let mut stream_dict = HashMap::new();
        stream_dict.insert("N".to_string(), Object::Integer(4));
        let obj = Object::Array(vec![
            Object::Name("ICCBased".to_string()),
            Object::Dictionary(stream_dict),
        ]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::ICCBased(4));
    }

    #[test]
    fn test_parse_color_space_iccbased_no_n() {
        use crate::object::Object;
        use std::collections::HashMap;
        let stream_dict = HashMap::new(); // No N entry
        let obj = Object::Array(vec![
            Object::Name("ICCBased".to_string()),
            Object::Dictionary(stream_dict),
        ]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::ICCBased(3)); // defaults to 3
    }

    #[test]
    fn test_parse_color_space_iccbased_short_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("ICCBased".to_string())]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::ICCBased(3)); // defaults to 3
    }

    #[test]
    fn test_parse_color_space_iccbased_non_dict_element() {
        use crate::object::Object;
        let obj = Object::Array(vec![
            Object::Name("ICCBased".to_string()),
            Object::Integer(42), // Not a dict
        ]);
        let cs = parse_color_space(&obj).unwrap();
        assert_eq!(cs, ColorSpace::ICCBased(3)); // defaults to 3
    }

    #[test]
    fn test_parse_color_space_unsupported_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Name("FancyColor".to_string())]);
        let result = parse_color_space(&obj);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_color_space_array_no_name() {
        use crate::object::Object;
        let obj = Object::Array(vec![Object::Integer(42)]);
        let result = parse_color_space(&obj);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_color_space_empty_array() {
        use crate::object::Object;
        let obj = Object::Array(vec![]);
        let result = parse_color_space(&obj);
        assert!(result.is_err());
    }

    // === PdfImage methods tests ===

    #[test]
    fn test_pdf_image_set_bbox() {
        let mut image = PdfImage::new(
            10,
            10,
            ColorSpace::DeviceGray,
            8,
            ImageData::Raw {
                pixels: vec![0; 100],
                format: PixelFormat::Grayscale,
            },
        );
        assert!(image.bbox().is_none());
        let bbox = Rect::new(10.0, 20.0, 30.0, 40.0);
        image.set_bbox(bbox);
        assert_eq!(*image.bbox().unwrap(), bbox);
    }

    #[test]
    fn test_pdf_image_set_ccitt_params() {
        let mut image = PdfImage::new(
            10,
            10,
            ColorSpace::DeviceGray,
            1,
            ImageData::Raw {
                pixels: vec![0; 10],
                format: PixelFormat::Grayscale,
            },
        );
        assert!(image.ccitt_params().is_none());
        let params = crate::decoders::CcittParams {
            columns: 10,
            rows: Some(10),
            ..Default::default()
        };
        image.set_ccitt_params(params.clone());
        assert!(image.ccitt_params().is_some());
        assert_eq!(image.ccitt_params().unwrap().columns, 10);
    }

    #[test]
    fn test_pdf_image_with_ccitt_params_constructor() {
        let params = crate::decoders::CcittParams {
            columns: 100,
            rows: Some(200),
            ..Default::default()
        };
        let image = PdfImage::with_ccitt_params(
            100,
            200,
            ColorSpace::DeviceGray,
            1,
            ImageData::Raw {
                pixels: vec![0; 100],
                format: PixelFormat::Grayscale,
            },
            params,
        );
        assert_eq!(image.width(), 100);
        assert_eq!(image.height(), 200);
        assert!(image.ccitt_params().is_some());
        assert!(image.bbox().is_none());
    }

    // === CMYK conversion edge cases ===

    #[test]
    fn test_cmyk_to_rgb_empty() {
        let cmyk: Vec<u8> = vec![];
        let rgb = cmyk_to_rgb(&cmyk);
        assert!(rgb.is_empty());
    }

    #[test]
    fn test_cmyk_to_rgb_partial_chunk_ignored() {
        // chunks_exact(4) ignores remainder
        let cmyk = vec![0, 0, 0, 0, 255]; // 4 + 1 extra byte
        let rgb = cmyk_to_rgb(&cmyk);
        assert_eq!(rgb.len(), 3); // only 1 complete pixel processed
    }

    // === to_dynamic_image tests ===

    #[test]
    fn test_to_dynamic_image_rgb() {
        let pixels = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceRGB,
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::RGB,
            },
        );
        let dyn_img = image.to_dynamic_image().unwrap();
        assert_eq!(dyn_img.width(), 2);
        assert_eq!(dyn_img.height(), 2);
    }

    #[test]
    fn test_to_dynamic_image_grayscale() {
        let pixels = vec![0, 128, 192, 255];
        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceGray,
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::Grayscale,
            },
        );
        let dyn_img = image.to_dynamic_image().unwrap();
        assert_eq!(dyn_img.width(), 2);
        assert_eq!(dyn_img.height(), 2);
    }

    #[test]
    fn test_to_dynamic_image_cmyk() {
        // 1 pixel CMYK -> RGB
        let pixels = vec![0, 0, 0, 0]; // white
        let image = PdfImage::new(
            1,
            1,
            ColorSpace::DeviceCMYK,
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::CMYK,
            },
        );
        let dyn_img = image.to_dynamic_image().unwrap();
        assert_eq!(dyn_img.width(), 1);
        assert_eq!(dyn_img.height(), 1);
    }

    #[test]
    fn test_to_dynamic_image_grayscale_as_other_colorspace() {
        // Grayscale format with non-DeviceGray colorspace falls into "other" branch
        let pixels = vec![128, 128, 128, 128];
        let image = PdfImage::new(
            2,
            2,
            ColorSpace::CalGray, // Not DeviceGray, so hits "other" branch
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::Grayscale,
            },
        );
        let dyn_img = image.to_dynamic_image().unwrap();
        assert_eq!(dyn_img.width(), 2);
        assert_eq!(dyn_img.height(), 2);
    }

    #[test]
    fn test_to_dynamic_image_rgb_non_device_rgb() {
        // RGB format with non-DeviceRGB colorspace falls into "other" branch
        let pixels = vec![128, 128, 128, 64, 64, 64, 32, 32, 32, 255, 255, 255];
        let image = PdfImage::new(
            2,
            2,
            ColorSpace::CalRGB, // Not DeviceRGB, so hits "other" branch
            8,
            ImageData::Raw {
                pixels,
                format: PixelFormat::RGB,
            },
        );
        let dyn_img = image.to_dynamic_image().unwrap();
        assert_eq!(dyn_img.width(), 2);
        assert_eq!(dyn_img.height(), 2);
    }

    // === expand_inline_image_dict tests ===

    #[test]
    fn test_expand_inline_image_dict_abbreviations() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("W".to_string(), Object::Integer(100));
        dict.insert("H".to_string(), Object::Integer(200));
        dict.insert("CS".to_string(), Object::Name("DeviceRGB".to_string()));
        dict.insert("BPC".to_string(), Object::Integer(8));
        dict.insert("F".to_string(), Object::Name("DCTDecode".to_string()));

        let expanded = expand_inline_image_dict(dict);

        assert!(expanded.contains_key("Width"));
        assert!(expanded.contains_key("Height"));
        assert!(expanded.contains_key("ColorSpace"));
        assert!(expanded.contains_key("BitsPerComponent"));
        assert!(expanded.contains_key("Filter"));
        assert!(!expanded.contains_key("W"));
    }

    #[test]
    fn test_expand_inline_image_dict_all_keys() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("DP".to_string(), Object::Null);
        dict.insert("IM".to_string(), Object::Boolean(true));
        dict.insert("I".to_string(), Object::Boolean(false));
        dict.insert("D".to_string(), Object::Array(vec![]));
        dict.insert("EF".to_string(), Object::Null);
        dict.insert("Intent".to_string(), Object::Name("RelativeColorimetric".to_string()));

        let expanded = expand_inline_image_dict(dict);

        assert!(expanded.contains_key("DecodeParms"));
        assert!(expanded.contains_key("ImageMask"));
        assert!(expanded.contains_key("Interpolate"));
        assert!(expanded.contains_key("Decode"));
        assert!(expanded.contains_key("EFontFile"));
        assert!(expanded.contains_key("Intent"));
    }

    #[test]
    fn test_expand_inline_image_dict_unknown_key_preserved() {
        use crate::object::Object;
        use std::collections::HashMap;

        let mut dict = HashMap::new();
        dict.insert("CustomKey".to_string(), Object::Integer(42));

        let expanded = expand_inline_image_dict(dict);

        assert!(expanded.contains_key("CustomKey"));
        assert_eq!(expanded.get("CustomKey").unwrap(), &Object::Integer(42));
    }

    #[test]
    fn test_expand_inline_image_dict_empty() {
        use std::collections::HashMap;
        let dict = HashMap::new();
        let expanded = expand_inline_image_dict(dict);
        assert!(expanded.is_empty());
    }

    // === ImageData tests ===

    #[test]
    fn test_image_data_jpeg_variant() {
        let data = ImageData::Jpeg(vec![0xFF, 0xD8]);
        match &data {
            ImageData::Jpeg(d) => assert_eq!(d, &[0xFF, 0xD8]),
            _ => panic!("Expected Jpeg"),
        }
    }

    #[test]
    fn test_image_data_raw_variant() {
        let data = ImageData::Raw {
            pixels: vec![1, 2, 3],
            format: PixelFormat::RGB,
        };
        match &data {
            ImageData::Raw { pixels, format } => {
                assert_eq!(pixels, &[1, 2, 3]);
                assert_eq!(*format, PixelFormat::RGB);
            },
            _ => panic!("Expected Raw"),
        }
    }

    #[test]
    fn test_image_data_equality() {
        let a = ImageData::Jpeg(vec![1, 2]);
        let b = ImageData::Jpeg(vec![1, 2]);
        let c = ImageData::Jpeg(vec![3, 4]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    // === save_raw_as_jpeg tests ===

    #[test]
    fn test_save_raw_grayscale_as_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test_gray.jpg");
        let pixels = vec![0, 128, 192, 255];
        let result = save_raw_as_jpeg(&pixels, 2, 2, PixelFormat::Grayscale, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    #[test]
    fn test_save_raw_cmyk_as_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("test_cmyk.jpg");
        let pixels = vec![255, 0, 0, 0]; // cyan
        let result = save_raw_as_jpeg(&pixels, 1, 1, PixelFormat::CMYK, &output_path);
        assert!(result.is_ok());
        assert!(output_path.exists());
    }

    // === PdfImage save methods with different data types ===

    #[test]
    fn test_pdf_image_save_grayscale_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("gray.png");
        let image = PdfImage::new(
            2,
            2,
            ColorSpace::DeviceGray,
            8,
            ImageData::Raw {
                pixels: vec![0, 128, 192, 255],
                format: PixelFormat::Grayscale,
            },
        );
        assert!(image.save_as_png(&output_path).is_ok());
    }

    #[test]
    fn test_pdf_image_save_cmyk_as_png() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("cmyk.png");
        let image = PdfImage::new(
            1,
            1,
            ColorSpace::DeviceCMYK,
            8,
            ImageData::Raw {
                pixels: vec![0, 0, 0, 0],
                format: PixelFormat::CMYK,
            },
        );
        assert!(image.save_as_png(&output_path).is_ok());
    }

    // === extract_image errors ===

    #[test]
    fn test_extract_image_not_a_stream() {
        use crate::object::Object;
        let obj = Object::Integer(42);
        let result = extract_image_from_xobject(None, &obj, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_missing_height() {
        use crate::object::Object;
        use std::collections::HashMap;
        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(100));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![]),
        };
        let result = extract_image_from_xobject(None, &xobject, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_missing_colorspace() {
        use crate::object::Object;
        use std::collections::HashMap;
        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(1));
        dict.insert("Height".to_string(), Object::Integer(1));
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![0, 0, 0]),
        };
        let result = extract_image_from_xobject(None, &xobject, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_image_default_bpc() {
        use crate::object::Object;
        use std::collections::HashMap;
        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(1));
        dict.insert("Height".to_string(), Object::Integer(1));
        // No BitsPerComponent - should default to 8
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![255, 0, 0]),
        };
        let image = extract_image_from_xobject(None, &xobject, None).unwrap();
        assert_eq!(image.bits_per_component(), 8);
    }

    #[test]
    fn test_extract_image_filter_array_multiple() {
        use crate::object::Object;
        use std::collections::HashMap;
        let mut dict = HashMap::new();
        dict.insert("Subtype".to_string(), Object::Name("Image".to_string()));
        dict.insert("Width".to_string(), Object::Integer(1));
        dict.insert("Height".to_string(), Object::Integer(1));
        dict.insert("BitsPerComponent".to_string(), Object::Integer(8));
        dict.insert("ColorSpace".to_string(), Object::Name("DeviceRGB".to_string()));
        // Filter is an integer (invalid) - should result in empty filter names
        dict.insert("Filter".to_string(), Object::Integer(42));
        let xobject = Object::Stream {
            dict,
            data: bytes::Bytes::from(vec![255, 0, 0]),
        };
        let image = extract_image_from_xobject(None, &xobject, None).unwrap();
        // Should still extract successfully (no filter applied)
        assert_eq!(image.width(), 1);
    }
}


/// Expand Indexed-colour sample indices to 8-bit RGB through the palette.
///
/// `cs` must be `[/Indexed base hival lookup]` with `lookup` already a byte string (the caller resolves an indirect
/// lookup stream). Supports 1/2/4/8-bit indices and DeviceGray/DeviceRGB/DeviceCMYK/ICCBased(N) bases.
/// Returns None when the palette cannot be read, so the caller keeps the raw data.
fn expand_indexed(
    cs: &crate::object::Object,
    data: &[u8],
    width: u32,
    height: u32,
    bpc: u8,
    decode: Option<&crate::object::Object>,
) -> Option<Vec<u8>> {
    use crate::object::Object;
    let arr = cs.as_array()?;
    if arr.len() < 4 || arr[0].as_name() != Some("Indexed") {
        return None;
    }
    let comps: usize = match &arr[1] {
        Object::Name(n) if n == "DeviceGray" || n == "G" => 1,
        Object::Name(n) if n == "DeviceRGB" || n == "RGB" => 3,
        Object::Name(n) if n == "DeviceCMYK" || n == "CMYK" => 4,
        Object::Array(a) if a.first().and_then(|o| o.as_name()) == Some("ICCBased") => {
            // Unresolved profile or missing /N: refuse rather than guess the component count.
            let n = a.get(1).and_then(|o| o.as_dict()).and_then(|d| d.get("N")).and_then(|o| o.as_integer())?;
            if n < 1 {
                return None;
            }
            n as usize
        },
        _ => return None,
    };
    if !matches!(comps, 1 | 3 | 4) {
        return None;
    }
    let hival = arr[2].as_integer()?;
    if !(0..=255).contains(&hival) {
        return None;
    }
    let hival = hival as usize;
    let lookup = arr[3].as_string()?;
    if lookup.len() < (hival + 1).checked_mul(comps)? {
        return None;
    }
    let bpc = bpc as usize;
    if !matches!(bpc, 1 | 2 | 4 | 8) {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let row_bytes = w.checked_mul(bpc)?.checked_add(7)? / 8;
    if data.len() < row_bytes.checked_mul(h)? {
        return None;
    }
    // /Decode [Dmin Dmax] maps sample s to Dmin + s*(Dmax-Dmin)/(2^bpc-1); default [0 2^bpc-1] is identity.
    let num = |o: &Object| match o {
        Object::Integer(v) => Some(*v as f64),
        Object::Real(v) => Some(*v as f64),
        _ => None,
    };
    let maxs = ((1usize << bpc) - 1) as f64;
    let dmap = match decode.and_then(|d| d.as_array()) {
        Some(a) if a.len() >= 2 => {
            let (d0, d1) = (num(&a[0])?, num(&a[1])?);
            if d0 == 0.0 && d1 == maxs { None } else { Some((d0, d1)) }
        },
        _ => None,
    };
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..w {
            let idx = if bpc == 8 {
                row[x] as usize
            } else {
                let bit = x * bpc;
                let byte = row[bit / 8];
                let shift = 8 - bpc - (bit % 8);
                ((byte >> shift) & ((1u8 << bpc) - 1)) as usize
            };
            let idx = match dmap {
                Some((d0, d1)) => (d0 + (idx as f64) * (d1 - d0) / maxs).round().max(0.0) as usize,
                None => idx,
            };
            let i = idx.min(hival) * comps;
            let c = &lookup[i..i + comps];
            match comps {
                1 => out.extend_from_slice(&[c[0], c[0], c[0]]),
                4 => {
                    let k = c[3] as f32 / 255.0;
                    let f = |v: u8| ((1.0 - v as f32 / 255.0) * (1.0 - k) * 255.0).round() as u8;
                    out.extend_from_slice(&[f(c[0]), f(c[1]), f(c[2])]);
                },
                _ => out.extend_from_slice(&c[..3]),
            }
        }
    }
    Some(out)
}


/// Undo /Matte preblending for one RGB pixel: c = m + (c' - m) / a (a > 0), clamped to 0..255.
fn unmatte_pixel(px: &mut [u8; 4], alpha: u8, matte: [f32; 3]) {
    if alpha == 0 {
        return;
    }
    let a = alpha as f32 / 255.0;
    for i in 0..3 {
        let m = matte[i] * 255.0;
        px[i] = (m + (px[i] as f32 - m) / a).round().clamp(0.0, 255.0) as u8;
    }
}

/// Map one 8-bit soft-mask sample through /Decode [d0 d1] to an 8-bit alpha.
pub(crate) fn decode_mask_sample(s: u8, d0: f64, d1: f64) -> u8 {
    ((d0 + (s as f64 / 255.0) * (d1 - d0)).clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Map an 8-bit soft mask of `mw`x`mh` samples onto a `w`x`h` image (nearest neighbour; the mask covers the same unit
/// square as the image). Returns None for empty or inconsistent masks, so the image stays opaque.
fn map_soft_mask(mask: &[u8], mw: i64, mh: i64, w: u32, h: u32) -> Option<Vec<u8>> {
    if mw <= 0 || mh <= 0 || w == 0 || h == 0 {
        return None;
    }
    let (mw, mh, w, h) = (mw as usize, mh as usize, w as usize, h as usize);
    if mask.len() != mw.checked_mul(mh)? {
        return None;
    }
    if (mw, mh) == (w, h) {
        return Some(mask.to_vec());
    }
    // Nearest neighbour on pixel centres: src = floor((2*dst+1)*src_len / (2*dst_len)).
    let centre = |d: usize, n_src: usize, n_dst: usize| -> Option<usize> {
        Some((d.checked_mul(2)?.checked_add(1)?.checked_mul(n_src)? / n_dst.checked_mul(2)?).min(n_src - 1))
    };
    let mut out = Vec::with_capacity(w.checked_mul(h)?);
    for y in 0..h {
        let my = centre(y, mh, h)?;
        for x in 0..w {
            out.push(mask[my * mw + centre(x, mw, w)?]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod smask_palette_tests {
    use super::*;
    use crate::object::Object;

    #[test]
    fn soft_mask_same_pixel_count_different_shape_is_resampled_not_reinterpreted() {
        // 2x6 mask on a 3x4 image: same count (12) but must be mapped spatially.
        let mask: Vec<u8> = (0..12).map(|i| if i % 2 == 0 { 0 } else { 255 }).collect();
        let a = map_soft_mask(&mask, 2, 6, 3, 4).unwrap();
        assert_eq!(a.len(), 12);
        // left column of the image maps to mask column 0 (all 0), right column to mask column 1 (all 255)
        for y in 0..4 {
            assert_eq!(a[y * 3], 0);
            assert_eq!(a[y * 3 + 2], 255);
        }
    }

    #[test]
    fn centre_sampling_all_pixels() {
        // enlarge 2 -> 3: centres map to [0,1,1]; reduce 3 -> 2: [0,2]
        assert_eq!(map_soft_mask(&[10, 20], 2, 1, 3, 1).unwrap(), vec![10, 20, 20]);
        assert_eq!(map_soft_mask(&[10, 20, 30], 3, 1, 2, 1).unwrap(), vec![10, 30]);
        assert_eq!(map_soft_mask(&[1, 2, 3, 4], 1, 4, 1, 2).unwrap(), vec![2, 4]);
    }

    fn smask_image(cs: &str, data: Vec<u8>, w: i64, matte: Vec<f64>) -> PdfImage {
        let mut d = std::collections::HashMap::new();
        d.insert("Subtype".to_string(), Object::Name("Image".into()));
        d.insert("Width".to_string(), Object::Integer(w));
        d.insert("Height".to_string(), Object::Integer(1));
        d.insert("BitsPerComponent".to_string(), Object::Integer(8));
        d.insert("ColorSpace".to_string(), Object::Name(cs.into()));
        d.insert("__SMaskData".to_string(), Object::String(vec![128; w as usize]));
        d.insert("__SMaskW".to_string(), Object::Integer(w));
        d.insert("__SMaskH".to_string(), Object::Integer(1));
        d.insert("__SMaskMatte".to_string(), Object::Array(matte.into_iter().map(Object::Real).collect()));
        let x = Object::Stream { dict: d.into_iter().collect(), data: data.into() };
        extract_image_from_xobject(None, &x, None).unwrap()
    }

    #[test]
    fn gray_matte_undone_end_to_end() {
        let px = smask_image("DeviceGray", vec![228], 1, vec![1.0]).to_dynamic_image().unwrap().to_rgba8();
        assert!((px.get_pixel(0, 0).0[0] as i32 - 201).abs() <= 1, "{:?}", px.get_pixel(0, 0));
        assert_eq!(px.get_pixel(0, 0).0[3], 128);
    }

    #[test]
    fn cmyk_matte_leaves_image_opaque_not_preblended_alpha() {
        let img = smask_image("DeviceCMYK", vec![0, 0, 0, 0], 1, vec![0.0, 0.0, 0.0, 0.0]);
        assert!(img.alpha().is_none());
    }

    #[test]
    fn matte_preblend_is_undone() {
        // original 200 at alpha 0.5 preblended on matte 1.0 (255): c' = 255 + (200-255)*0.5 = 227.5 -> 228
        let mut px = [228u8, 228, 228, 0];
        unmatte_pixel(&mut px, 128, [1.0, 1.0, 1.0]);
        assert!((px[0] as i32 - 200).abs() <= 1, "{}", px[0]);
        let mut z = [7u8, 7, 7, 0];
        unmatte_pixel(&mut z, 0, [1.0, 1.0, 1.0]);
        assert_eq!(z[0], 7);
    }

    #[test]
    fn mask_decode_ranges() {
        assert_eq!(decode_mask_sample(255, 0.0, 0.5), 128);
        assert_eq!(decode_mask_sample(0, 0.5, 0.0), 128);
        assert_eq!(decode_mask_sample(255, 0.5, 0.0), 0);
        assert_eq!(decode_mask_sample(0, 1.0, 0.0), 255);
        assert_eq!(decode_mask_sample(200, 0.0, 1.0), 200);
    }

    #[test]
    fn soft_mask_bad_length_is_rejected() {
        assert!(map_soft_mask(&[0u8; 5], 2, 3, 2, 3).is_none());
        assert!(map_soft_mask(&[0u8; 6], -1, 3, 2, 3).is_none());
    }

    fn cs(base: Object, hival: i64, lookup: Vec<u8>) -> Object {
        Object::Array(vec![Object::Name("Indexed".into()), base, Object::Integer(hival), Object::String(lookup)])
    }

    #[test]
    fn malformed_palette_returns_none_not_panic() {
        assert!(expand_indexed(&cs(Object::Name("DeviceRGB".into()), -1, vec![0; 3]), &[0], 1, 1, 8, None).is_none());
        assert!(expand_indexed(&cs(Object::Name("DeviceRGB".into()), 300, vec![0; 3]), &[0], 1, 1, 8, None).is_none());
        let icc2 = Object::Array(vec![
            Object::Name("ICCBased".into()),
            Object::Dictionary([("N".to_string(), Object::Integer(2))].into_iter().collect()),
        ]);
        assert!(expand_indexed(&cs(icc2, 0, vec![0; 2]), &[0], 1, 1, 8, None).is_none());
    }

    #[test]
    fn reversed_decode_flips_one_bit_indices() {
        let c = cs(Object::Name("DeviceGray".into()), 1, vec![0, 255]);
        let dec = Object::Array(vec![Object::Integer(1), Object::Integer(0)]);
        assert_eq!(expand_indexed(&c, &[0b1000_0000], 2, 1, 1, None).unwrap(), vec![255, 255, 255, 0, 0, 0]);
        assert_eq!(expand_indexed(&c, &[0b1000_0000], 2, 1, 1, Some(&dec)).unwrap(), vec![0, 0, 0, 255, 255, 255]);
    }

    fn icc(n: i64) -> Object {
        let d = [("N".to_string(), Object::Integer(n))].into_iter().collect();
        Object::Array(vec![Object::Name("ICCBased".into()), Object::Stream { dict: d, data: Vec::new().into() }])
    }

    #[test]
    fn icc_resolved_profile_n1_and_n4() {
        assert_eq!(expand_indexed(&cs(icc(1), 0, vec![7]), &[0], 1, 1, 8, None).unwrap(), vec![7, 7, 7]);
        assert_eq!(expand_indexed(&cs(icc(4), 0, vec![0, 0, 0, 0]), &[0], 1, 1, 8, None).unwrap(), vec![255, 255, 255]);
    }

    #[test]
    fn icc_unresolved_reference_is_refused() {
        let r = Object::Array(vec![Object::Name("ICCBased".into()), Object::Reference(crate::object::ObjectRef::new(9, 0))]);
        assert!(expand_indexed(&cs(r, 0, vec![0, 0, 0]), &[0], 1, 1, 8, None).is_none());
    }

    #[test]
    fn valid_palette_expands() {
        let out = expand_indexed(&cs(Object::Name("DeviceRGB".into()), 1, vec![1, 2, 3, 4, 5, 6]), &[1, 0], 2, 1, 8, None).unwrap();
        assert_eq!(out, vec![4, 5, 6, 1, 2, 3]);
    }
}
