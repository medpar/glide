import CoreVideo
import Metal
import QuartzCore

/// Draws decoded NV12 frames into a CAMetalLayer as soon as they arrive,
/// on its own thread, always skipping to the newest frame.
final class Renderer {
    let layer: CAMetalLayer
    /// Called on the render thread after a frame is on screen: (frame, arrival → presented ms).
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
    private var occluded = false
    private var running = true
    private let signal = DispatchSemaphore(value: 0)
    private var thread: Thread?

    private static var sharedLibrary: MTLLibrary?
    /// Frames handed to the display (for diagnostics).
    private(set) var drawnFrames = 0
    private(set) var skippedNoDrawable = 0
    /// Frames replaced by a newer one while waiting for a drawable.
    private(set) var supersededFrames = 0
    /// Sums for averages (ms): arrival→decoded, decoded→drawable, drawable→committed.
    private(set) var stageSums = (decode: 0.0, wait: 0.0, encode: 0.0)

    init?() {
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
        desc.colorAttachments[0].pixelFormat = .bgra8Unorm
        guard let pipeline = try? device.makeRenderPipelineState(descriptor: desc) else { return nil }
        self.pipeline = pipeline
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
        layer.pixelFormat = .bgra8Unorm
        layer.framebufferOnly = true
        layer.isOpaque = true
        layer.maximumDrawableCount = 2
        layer.displaySyncEnabled = true
        layer.presentsWithTransaction = false
        layer.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        layer.backgroundColor = CGColor(gray: 0, alpha: 1)

        let t = Thread { [weak self] in self?.loop() }
        t.name = "glide.render"
        t.qualityOfService = .userInteractive
        thread = t
        t.start()
    }

    deinit {
        stop()
    }

    func stop() {
        lock.lock()
        running = false
        lock.unlock()
        signal.signal()
    }

    /// Main thread: avoid blocking for 1 s inside `nextDrawable()` while minimized or hidden.
    func setOccluded(_ isOccluded: Bool) {
        lock.lock()
        let wasOccluded = occluded
        occluded = isOccluded
        if wasOccluded && !isOccluded && pending == nil { pending = lastFrame }
        let wake = wasOccluded && !isOccluded && pending != nil
        lock.unlock()
        if wake { signal.signal() }
    }

    /// Any thread.
    func submit(_ frame: DecodedFrame) {
        lock.lock()
        if occluded {
            lastFrame = frame
            lock.unlock()
            return
        }
        if pending != nil { supersededFrames += 1 }
        pending = frame
        lock.unlock()
        signal.signal()
    }

    /// Main thread: the view resized or moved to a screen with another scale.
    func resize(_ size: CGSize) {
        let s = CGSize(width: max(16, size.width.rounded()), height: max(16, size.height.rounded()))
        lock.lock()
        let changed = s != drawableSize
        drawableSize = s
        if changed && pending == nil && !occluded { pending = lastFrame }
        lock.unlock()
        if changed { signal.signal() }
    }

    /// The newest decoded frame, drawn or not (thumbnails, test runs).
    var latestPixelBuffer: CVPixelBuffer? {
        lock.lock()
        defer { lock.unlock() }
        return (pending ?? lastFrame)?.pixelBuffer
    }

    private func loop() {
        while true {
            signal.wait()
            lock.lock()
            if !running {
                lock.unlock()
                return
            }
            let ready = pending != nil && !occluded
            let size = drawableSize
            lock.unlock()
            guard ready else { continue }
            autoreleasepool { draw(size: size) }
        }
    }

    private func draw(size: CGSize) {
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
        guard let frame = pending else {
            lock.unlock()
            return
        }
        pending = nil
        lock.unlock()
        // Signals for frames consumed here are left over; the loop skips them.

        let pb = frame.pixelBuffer
        let w = CVPixelBufferGetWidthOfPlane(pb, 0)
        let h = CVPixelBufferGetHeightOfPlane(pb, 0)
        var yRef: CVMetalTexture?
        var cRef: CVMetalTexture?
        CVMetalTextureCacheCreateTextureFromImage(nil, cache, pb, nil, .r8Unorm, w, h, 0, &yRef)
        CVMetalTextureCacheCreateTextureFromImage(nil, cache, pb, nil, .rg8Unorm, w / 2, h / 2, 1, &cRef)
        guard let yRef, let cRef, let yTex = CVMetalTextureGetTexture(yRef), let cTex = CVMetalTextureGetTexture(cRef) else { return }

        // Aspect-fit the video into the drawable.
        let vw = Double(w), vh = Double(h)
        let dw = Double(size.width), dh = Double(size.height)
        // When the PC matches the window (give or take the point an even size
        // costs), draw at a whole scale on whole pixels and crop or pad that
        // point: a fraction of a pixel off would blur every letter.
        let fit = PictureFit(video: CGSize(width: vw, height: vh), drawable: CGSize(width: dw, height: dh))
        let scale = fit.scale
        let fw = vw * scale, fh = vh * scale
        let x0 = fit.x, y0 = fit.top
        var rect = SIMD4<Float>(
            Float(x0 / dw * 2 - 1), Float(1 - y0 / dh * 2),
            Float((x0 + fw) / dw * 2 - 1), Float(1 - (y0 + fh) / dh * 2))
        // x,y: texel size; z: scale (output px per source px); w: 1.0 = full-range BT.709, 0.0 = studio range
        var params = SIMD4<Float>(Float(1 / vw), Float(1 / vh), Float(scale), frame.fullRange ? 1.0 : 0.0)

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
        enc.setVertexBytes(&rect, length: MemoryLayout<SIMD4<Float>>.size, index: 0)
        enc.setFragmentTexture(yTex, index: 0)
        enc.setFragmentTexture(cTex, index: 1)
        enc.setFragmentSamplerState(sampler, index: 0)
        enc.setFragmentBytes(&params, length: MemoryLayout<SIMD4<Float>>.size, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        enc.endEncoding()

        let callback = onPresented
        drawable.addPresentedHandler { d in
            guard d.presentedTime > 0 else { return }
            callback?(frame, (d.presentedTime - frame.arrival) * 1000)
        }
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

    // Catmull-Rom (9 bilinear taps) for luma when enlarging, 4-tap box when
    // shrinking, MPEG-2 left-sited chroma alignment (+0.5 luma texel in X),
    // BT.709 (full range or studio range) to sRGB.
    private static let shaderSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VOut { float4 pos [[position]]; float2 uv; };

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

    fragment float4 glide_fragment(VOut in [[stage_in]],
                                   texture2d<float> yTex [[texture(0)]],
                                   texture2d<float> cTex [[texture(1)]],
                                   sampler s [[sampler(0)]],
                                   constant float4 &p [[buffer(0)]]) {
        float2 texel = p.xy;
        float scale = p.z;
        // D3D11 VideoProcessor outputs MPEG-2 left-sited 4:2:0 chroma: chroma sample i
        // aligns with luma column 2i, so offset UV by +0.5 luma texel horizontally.
        float2 cUV = float2(in.uv.x + 0.5 * texel.x, in.uv.y);
        float y;
        float2 c;
        if (scale > 1.01) {
            y = lumaCatmullRom(yTex, s, in.uv, texel);
            c = cTex.sample(s, cUV).rg;
        } else if (scale < 0.99) {
            float2 d = texel * (0.25 / scale);
            y = 0.25 * (yTex.sample(s, in.uv + float2(-d.x, -d.y)).r + yTex.sample(s, in.uv + float2(d.x, -d.y)).r +
                        yTex.sample(s, in.uv + float2(-d.x, d.y)).r + yTex.sample(s, in.uv + float2(d.x, d.y)).r);
            c = 0.25 * (cTex.sample(s, cUV + float2(-d.x, -d.y)).rg + cTex.sample(s, cUV + float2(d.x, -d.y)).rg +
                        cTex.sample(s, cUV + float2(-d.x, d.y)).rg + cTex.sample(s, cUV + float2(d.x, d.y)).rg);
        } else {
            y = yTex.sample(s, in.uv).r;
            c = cTex.sample(s, cUV).rg;
        }
        float Y, Cb, Cr;
        if (p.w > 0.5) {
            Y = y;
            Cb = c.x - (128.0 / 255.0);
            Cr = c.y - (128.0 / 255.0);
        } else {
            Y = (y - 16.0 / 255.0) * (255.0 / 219.0);
            Cb = (c.x - 128.0 / 255.0) * (255.0 / 224.0);
            Cr = (c.y - 128.0 / 255.0) * (255.0 / 224.0);
        }
        float3 rgb = float3(
            Y + 1.57480 * Cr,
            Y - 0.187324 * Cb - 0.468124 * Cr,
            Y + 1.85560 * Cb
        );
        return float4(saturate(rgb), 1.0);
    }
    """
}

/// Where the picture goes in the drawable, in pixels. Shared by the renderer
/// and the mouse mapping so clicks land where the picture is drawn.
struct PictureFit {
    let scale: Double
    let x: Double
    let top: Double

    init(video: CGSize, drawable: CGSize) {
        let vw = Double(video.width), vh = Double(video.height)
        let dw = Double(drawable.width), dh = Double(drawable.height)
        let fit = min(dw / vw, dh / vh)
        // The PC fitted to the window: the picture is the view's size in points
        // (1×) or native Retina pixels (2×), at most a couple of pixels off (even sizes).
        let k = max(1, fit.rounded())
        if abs(vw * k - dw) <= 2 * k && abs(vh * k - dh) <= 2 * k {
            scale = k
            x = ((dw - vw * k) / 2).rounded(.towardZero)
            top = ((dh - vh * k) / 2).rounded(.towardZero)
        } else {
            scale = fit
            x = (dw - vw * fit) / 2
            top = (dh - vh * fit) / 2
        }
    }
}
