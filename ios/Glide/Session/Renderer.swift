import CoreVideo
import Metal
import QuartzCore
import UIKit

/// Draws decoded NV12 frames into a CAMetalLayer as soon as they arrive, on
/// its own thread, always skipping to the newest frame. The picture goes where
/// the session view's viewport puts it, so zooming and panning resample the
/// PC's own pixels instead of enlarging what's already on screen.
final class Renderer {
    let layer: CAMetalLayer
    /// Called after a frame is on screen: (frame, arrival → presented ms). In the
    /// simulator, which doesn't report presentation, when the GPU has drawn it.
    var onPresented: ((DecodedFrame, Double) -> Void)?

    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private let sampler: MTLSamplerState
    private var textureCache: CVMetalTextureCache?

    private let lock = NSLock()
    private var pending: DecodedFrame?
    private var lastFrame: DecodedFrame?
    private var drawableSize = CGSize(width: 16, height: 16)
    /// Where the picture goes in the drawable, in pixels.
    private var target = CGRect.zero
    private var paused = false
    private var running = true
    private let signal = DispatchSemaphore(value: 0)

    /// Keeps the screen at its full rate (120 Hz on ProMotion) while frames
    /// flow: iOS picks the refresh rate from the display links asking for one.
    /// Frames are drawn the moment they're decoded, not on its ticks, so none
    /// waits for the next tick before it goes to the screen.
    private var link: CADisplayLink?
    private var linkRunning = false
    private var lastActivity: CFTimeInterval = 0

    private static var sharedLibrary: MTLLibrary?
    /// Frames handed to the display (for diagnostics).
    private(set) var drawnFrames = 0
    private(set) var skippedNoDrawable = 0
    /// Frames replaced by a newer one while waiting for a drawable.
    private(set) var supersededFrames = 0
    /// Sums for averages (ms): arrival→decoded, decoded→drawable, drawable→committed.
    private(set) var stageSums = (decode: 0.0, wait: 0.0, encode: 0.0)

    init?(maxFps: Int) {
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else { return nil }
        self.device = device
        self.queue = queue
        let library: MTLLibrary
        if let lib = Renderer.sharedLibrary {
            library = lib
        } else {
            guard let lib = try? device.makeLibrary(source: Renderer.shaderSource, options: nil) else { return nil }
            Renderer.sharedLibrary = lib
            library = lib
        }
        let desc = MTLRenderPipelineDescriptor()
        desc.vertexFunction = library.makeFunction(name: "glide_vertex")
        desc.fragmentFunction = library.makeFunction(name: "glide_fragment")
        // 10-bit output keeps the gradients of 10-bit HEVC as smooth as they came.
        let pixelFormat: MTLPixelFormat
        desc.colorAttachments[0].pixelFormat = .bgr10a2Unorm
        if let p10 = try? device.makeRenderPipelineState(descriptor: desc) {
            self.pipeline = p10
            pixelFormat = .bgr10a2Unorm
        } else {
            desc.colorAttachments[0].pixelFormat = .bgra8Unorm
            guard let p8 = try? device.makeRenderPipelineState(descriptor: desc) else { return nil }
            self.pipeline = p8
            pixelFormat = .bgra8Unorm
        }
        let sd = MTLSamplerDescriptor()
        sd.minFilter = .linear
        sd.magFilter = .linear
        sd.sAddressMode = .clampToEdge
        sd.tAddressMode = .clampToEdge
        guard let sampler = device.makeSamplerState(descriptor: sd) else { return nil }
        self.sampler = sampler
        CVMetalTextureCacheCreate(nil, nil, device, nil, &textureCache)

        layer = CAMetalLayer()
        layer.device = device
        layer.pixelFormat = pixelFormat
        layer.framebufferOnly = true
        layer.isOpaque = true
        layer.maximumDrawableCount = 2
        layer.presentsWithTransaction = false
        layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        layer.backgroundColor = UIColor.black.cgColor

        let fps = Float(max(30, maxFps))
        let link = CADisplayLink(target: LinkTarget { [weak self] in self?.tick() }, selector: #selector(LinkTarget.fire))
        link.preferredFrameRateRange = CAFrameRateRange(minimum: min(60, fps), maximum: fps, preferred: fps)
        link.isPaused = true
        link.add(to: .main, forMode: .common)
        self.link = link

        let t = Thread { [weak self] in self?.loop() }
        t.name = "glide.render"
        t.qualityOfService = .userInteractive
        t.start()
    }

    deinit {
        stop()
    }

    /// Main thread.
    func stop() {
        link?.invalidate()
        link = nil
        lock.lock()
        running = false
        lock.unlock()
        signal.signal()
    }

    /// Main thread: nothing may be drawn while the app is in the background.
    func setPaused(_ isPaused: Bool) {
        lock.lock()
        let resumed = paused && !isPaused
        paused = isPaused
        if resumed && pending == nil { pending = lastFrame }
        let wake = resumed && pending != nil
        lock.unlock()
        if wake { signal.signal() }
    }

    /// Any thread.
    func submit(_ frame: DecodedFrame) {
        lock.lock()
        if paused {
            lastFrame = frame
            lock.unlock()
            return
        }
        if pending != nil { supersededFrames += 1 }
        pending = frame
        lastActivity = CACurrentMediaTime()
        let startLink = !linkRunning
        linkRunning = true
        lock.unlock()
        signal.signal()
        if startLink { DispatchQueue.main.async { self.link?.isPaused = false } }
    }

    /// Main thread: the drawable's size and where the picture goes in it, in pixels.
    func place(_ rect: CGRect, drawable size: CGSize) {
        let s = CGSize(width: max(16, size.width.rounded()), height: max(16, size.height.rounded()))
        lock.lock()
        let changed = s != drawableSize || rect != target
        drawableSize = s
        target = rect
        if changed && pending == nil && !paused { pending = lastFrame }
        let wake = changed && pending != nil
        lock.unlock()
        if wake { signal.signal() }
    }

    /// The newest decoded frame, drawn or not (test runs).
    var latestPixelBuffer: CVPixelBuffer? {
        lock.lock()
        defer { lock.unlock() }
        return (pending ?? lastFrame)?.pixelBuffer
    }

    /// Main thread, every screen refresh while frames flow.
    private func tick() {
        lock.lock()
        let idle = CACurrentMediaTime() - lastActivity > 1
        if idle { linkRunning = false }
        lock.unlock()
        // A still picture doesn't need the screen at 120 Hz.
        if idle { link?.isPaused = true }
    }

    private func loop() {
        while true {
            signal.wait()
            lock.lock()
            if !running {
                lock.unlock()
                return
            }
            let ready = pending != nil && !paused
            let size = drawableSize
            let rect = target
            lock.unlock()
            guard ready, rect.width >= 1, rect.height >= 1 else { continue }
            autoreleasepool { draw(size: size, rect: rect) }
        }
    }

    private func draw(size: CGSize, rect: CGRect) {
        guard let cache = textureCache else { return }
        if layer.drawableSize != size { layer.drawableSize = size }
        // Get the drawable first (this can wait for the display), then take
        // the newest frame, so a frame that arrived meanwhile isn't shown late.
        guard let drawable = layer.nextDrawable(), let cmd = queue.makeCommandBuffer() else {
            skippedNoDrawable += 1
            return
        }
        let gotDrawable = CACurrentMediaTime()
        lock.lock()
        guard let frame = pending, !paused else {
            lock.unlock()
            return
        }
        pending = nil
        // The viewport may have moved while waiting for the drawable.
        let rect = target
        lock.unlock()
        // Signals for frames consumed here are left over; the loop skips them.

        let pb = frame.pixelBuffer
        let w = CVPixelBufferGetWidthOfPlane(pb, 0)
        let h = CVPixelBufferGetHeightOfPlane(pb, 0)
        let pbFmt = CVPixelBufferGetPixelFormatType(pb)
        let tenBit = (pbFmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
                      pbFmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange)
        let yFmt: MTLPixelFormat = tenBit ? .r16Unorm : .r8Unorm
        let cFmt: MTLPixelFormat = tenBit ? .rg16Unorm : .rg8Unorm
        var yRef: CVMetalTexture?
        var cRef: CVMetalTexture?
        CVMetalTextureCacheCreateTextureFromImage(nil, cache, pb, nil, yFmt, w, h, 0, &yRef)
        CVMetalTextureCacheCreateTextureFromImage(nil, cache, pb, nil, cFmt, w / 2, h / 2, 1, &cRef)
        guard let yRef, let cRef, let yTex = CVMetalTextureGetTexture(yRef), let cTex = CVMetalTextureGetTexture(cRef) else { return }

        let vw = Double(w), vh = Double(h)
        let dw = Double(size.width), dh = Double(size.height)
        let x0 = Double(rect.minX), y0 = Double(rect.minY)
        let fw = Double(rect.width), fh = Double(rect.height)
        let scale = fw / vw
        var quad = SIMD4<Float>(
            Float(x0 / dw * 2 - 1), Float(1 - y0 / dh * 2),
            Float((x0 + fw) / dw * 2 - 1), Float(1 - (y0 + fh) / dh * 2))
        // Precompute exact BT.709 range scalars on CPU (branchless in fragment shader).
        // 10-bit P010 stores 10-bit values in the upper 10 bits of uint16 (v << 6).
        let yMin: Float
        let yScale: Float
        let cMid: Float
        let cScale: Float
        if tenBit {
            if frame.fullRange {
                yMin = 0
                yScale = 65535.0 / 65472.0
                cMid = (512.0 * 64.0) / 65535.0
                cScale = 65535.0 / 65472.0
            } else {
                yMin = (64.0 * 64.0) / 65535.0
                yScale = 65535.0 / (876.0 * 64.0)
                cMid = (512.0 * 64.0) / 65535.0
                cScale = 65535.0 / (896.0 * 64.0)
            }
        } else if frame.fullRange {
            yMin = 0
            yScale = 1
            cMid = 128.0 / 255.0
            cScale = 1
        } else {
            yMin = 16.0 / 255.0
            yScale = 255.0 / 219.0
            cMid = 128.0 / 255.0
            cScale = 255.0 / 224.0
        }
        var params = RenderParams(
            texel: SIMD2<Float>(Float(1 / vw), Float(1 / vh)),
            scale: Float(scale),
            yMin: yMin,
            yScale: yScale,
            cMid: cMid,
            cScale: cScale,
            pad: 0
        )

        let coversAll = x0 <= 0 && y0 <= 0 && (x0 + fw) >= dw && (y0 + fh) >= dh
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = drawable.texture
        pass.colorAttachments[0].loadAction = coversAll ? .dontCare : .clear
        if !coversAll {
            pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        }
        pass.colorAttachments[0].storeAction = .store
        guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return }
        enc.setRenderPipelineState(pipeline)
        enc.setVertexBytes(&quad, length: MemoryLayout<SIMD4<Float>>.size, index: 0)
        enc.setFragmentTexture(yTex, index: 0)
        enc.setFragmentTexture(cTex, index: 1)
        enc.setFragmentSamplerState(sampler, index: 0)
        enc.setFragmentBytes(&params, length: MemoryLayout<RenderParams>.size, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        enc.endEncoding()

        let callback = onPresented
        #if targetEnvironment(simulator)
        // The simulator doesn't say when a drawable reaches the screen: count to the GPU finishing.
        cmd.addCompletedHandler { _ in callback?(frame, (CACurrentMediaTime() - frame.arrival) * 1000) }
        #else
        drawable.addPresentedHandler { d in
            guard d.presentedTime > 0 else { return }
            callback?(frame, (d.presentedTime - frame.arrival) * 1000)
        }
        #endif
        cmd.present(drawable)
        // Keep the CoreVideo textures alive until the GPU is done.
        cmd.addCompletedHandler { _ in _ = yRef; _ = cRef }
        cmd.commit()
        let committed = CACurrentMediaTime()

        lock.lock()
        lastFrame = frame
        drawnFrames += 1
        let count = drawnFrames
        if frame.decoded > 0 {
            stageSums.decode += (frame.decoded - frame.arrival) * 1000
            stageSums.wait += (gotDrawable - frame.decoded) * 1000
        }
        stageSums.encode += (committed - gotDrawable) * 1000
        lock.unlock()

        if count % 120 == 0 {
            CVMetalTextureCacheFlush(cache, 0)
        }
    }

    private struct RenderParams {
        var texel: SIMD2<Float>
        var scale: Float
        var yMin: Float
        var yScale: Float
        var cMid: Float
        var cScale: Float
        var pad: Float
    }

    // Catmull-Rom (9 bilinear taps) for luma when enlarging, 4-tap box when
    // shrinking, joint-bilateral luma-guided upsampling for MPEG-2 left-sited
    // 4:2:0 chroma (eliminates color bleeding on colored text and window edges),
    // and branchless 8/10-bit BT.709 (full or studio range) to sRGB.
    private static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VOut { float4 pos [[position]]; float2 uv; };

    struct RenderParams {
        float2 texel;
        float scale;
        float yMin;
        float yScale;
        float cMid;
        float cScale;
        float pad;
    };

    vertex VOut glide_vertex(uint vid [[vertex_id]], constant float4 &r [[buffer(0)]]) {
        float2 p[4] = { float2(r.x, r.y), float2(r.z, r.y), float2(r.x, r.w), float2(r.z, r.w) };
        float2 t[4] = { float2(0, 0), float2(1, 0), float2(0, 1), float2(1, 1) };
        VOut o;
        o.pos = float4(p[vid], 0, 1);
        o.uv = t[vid];
        return o;
    }

    static float lumaCatmullRom(texture2d<float> tex, sampler s, float2 uv, float2 texel) {
        float2 size = 1.0 / texel;
        float2 samplePos = uv * size;
        float2 texPos1 = floor(samplePos - 0.5) + 0.5;
        float2 f = samplePos - texPos1;
        float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
        float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
        float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
        float2 w3 = f * f * (-0.5 + 0.5 * f);
        float2 w12 = w1 + w2;
        float2 offset12 = w2 / w12;
        float2 texPos0 = (texPos1 - 1.0) * texel;
        float2 texPos3 = (texPos1 + 2.0) * texel;
        float2 texPos12 = (texPos1 + offset12) * texel;
        float r = 0.0;
        r += tex.sample(s, float2(texPos0.x, texPos0.y)).r * w0.x * w0.y;
        r += tex.sample(s, float2(texPos12.x, texPos0.y)).r * w12.x * w0.y;
        r += tex.sample(s, float2(texPos3.x, texPos0.y)).r * w3.x * w0.y;
        r += tex.sample(s, float2(texPos0.x, texPos12.y)).r * w0.x * w12.y;
        r += tex.sample(s, float2(texPos12.x, texPos12.y)).r * w12.x * w12.y;
        r += tex.sample(s, float2(texPos3.x, texPos12.y)).r * w3.x * w12.y;
        r += tex.sample(s, float2(texPos0.x, texPos3.y)).r * w0.x * w3.y;
        r += tex.sample(s, float2(texPos12.x, texPos3.y)).r * w12.x * w3.y;
        r += tex.sample(s, float2(texPos3.x, texPos3.y)).r * w3.x * w3.y;
        return r;
    }

    // Joint-bilateral luma-guided 4:2:0 chroma upsampling for MPEG-2 left-sited
    // chroma. Each of the 4 surrounding chroma samples is weighted by both spatial
    // distance and how closely its co-located luma matches the current pixel's luma,
    // snapping chroma cleanly to sharp text stems and UI borders without ringing.
    static float2 chromaBilateral(texture2d<float> yTex, texture2d<float> cTex, sampler s, float2 uv, float2 texel, float y) {
        float2 lumaSize = 1.0 / texel;
        float2 chromaSize = lumaSize * 0.5;
        float2 lumaCoord = uv * lumaSize;
        float2 cPos = float2(lumaCoord.x * 0.5 + 0.25, lumaCoord.y * 0.5);
        float2 baseIdx = floor(cPos - 0.5);
        float2 f = cPos - (baseIdx + 0.5);

        float2 c00 = (baseIdx + float2(0.5, 0.5)) / chromaSize;
        float2 c10 = (baseIdx + float2(1.5, 0.5)) / chromaSize;
        float2 c01 = (baseIdx + float2(0.5, 1.5)) / chromaSize;
        float2 c11 = (baseIdx + float2(1.5, 1.5)) / chromaSize;

        float2 y00 = (baseIdx * 2.0 + float2(0.5, 1.0)) * texel;
        float2 y10 = (baseIdx * 2.0 + float2(2.5, 1.0)) * texel;
        float2 y01 = (baseIdx * 2.0 + float2(0.5, 3.0)) * texel;
        float2 y11 = (baseIdx * 2.0 + float2(2.5, 3.0)) * texel;

        float d00 = y - yTex.sample(s, y00).r;
        float d10 = y - yTex.sample(s, y10).r;
        float d01 = y - yTex.sample(s, y01).r;
        float d11 = y - yTex.sample(s, y11).r;

        constexpr float k = 1600.0;
        float w00 = (1.0 - f.x) * (1.0 - f.y) / (1.0 + d00 * d00 * k) + 1e-5;
        float w10 = f.x * (1.0 - f.y) / (1.0 + d10 * d10 * k) + 1e-5;
        float w01 = (1.0 - f.x) * f.y / (1.0 + d01 * d01 * k) + 1e-5;
        float w11 = f.x * f.y / (1.0 + d11 * d11 * k) + 1e-5;

        return (cTex.sample(s, c00).rg * w00 +
                cTex.sample(s, c10).rg * w10 +
                cTex.sample(s, c01).rg * w01 +
                cTex.sample(s, c11).rg * w11) / (w00 + w10 + w01 + w11);
    }

    fragment float4 glide_fragment(VOut in [[stage_in]],
                                   texture2d<float> yTex [[texture(0)]],
                                   texture2d<float> cTex [[texture(1)]],
                                   sampler s [[sampler(0)]],
                                   constant RenderParams &p [[buffer(0)]]) {
        float2 texel = p.texel;
        float scale = p.scale;
        float y;
        float2 c;
        if (scale > 1.01) {
            y = lumaCatmullRom(yTex, s, in.uv, texel);
            c = chromaBilateral(yTex, cTex, s, in.uv, texel, y);
        } else if (scale < 0.99) {
            float2 cUV = float2(in.uv.x + 0.5 * texel.x, in.uv.y);
            float2 d = texel * (0.25 / scale);
            y = 0.25 * (yTex.sample(s, in.uv + float2(-d.x, -d.y)).r + yTex.sample(s, in.uv + float2(d.x, -d.y)).r +
                        yTex.sample(s, in.uv + float2(-d.x, d.y)).r + yTex.sample(s, in.uv + float2(d.x, d.y)).r);
            c = 0.25 * (cTex.sample(s, cUV + float2(-d.x, -d.y)).rg + cTex.sample(s, cUV + float2(d.x, -d.y)).rg +
                        cTex.sample(s, cUV + float2(-d.x, d.y)).rg + cTex.sample(s, cUV + float2(d.x, d.y)).rg);
        } else {
            y = yTex.sample(s, in.uv).r;
            c = chromaBilateral(yTex, cTex, s, in.uv, texel, y);
        }
        float Y = (y - p.yMin) * p.yScale;
        float Cb = (c.x - p.cMid) * p.cScale;
        float Cr = (c.y - p.cMid) * p.cScale;
        float3 rgb = float3(
            Y + 1.57480 * Cr,
            Y - 0.187324 * Cb - 0.468124 * Cr,
            Y + 1.85560 * Cb
        );
        return float4(saturate(rgb), 1.0);
    }
    """
}
