import QtQuick
import qs.Commons

// Sonic Dawn mark: rising sun arc above a horizon line with 5 vertical soundwave
// reflection bars below. Animates smoothly with Zora's live state:
//   - paused / stopped: sun sets below the horizon, bars collapse & dim
//   - idle: sun sits risen above the horizon, calm reflection bars
//   - listening: sun rises slightly higher in accent color, bars ripple live
//   - running: smooth left-to-right wave sweep across the 5 bars
//   - failed / degraded: sun half-dips in urgent color
Canvas {
  id: canvas

  property string zoraState: "idle"
  property bool reducedMotion: false
  property color strokeColor: "#ffffff"
  property color accentColor: "#f5a623"
  property color urgentColor: "#e85d75"

  width: 24
  height: 24
  antialiasing: true
  renderStrategy: Canvas.Cooperative

  readonly property bool isDown: zoraState === "paused" || zoraState === "stopped"
  readonly property bool isAnimating: zoraState === "listening" || zoraState === "running"
  readonly property bool isUrgent: zoraState === "failed" || zoraState === "degraded"
  readonly property bool isHighlighted: zoraState === "listening" || zoraState === "running" || zoraState === "done"

  // 0.0 = sun hidden below horizon, 1.0 = full dawn arc above horizon
  property real sunRise: isDown ? 0.0 : (isUrgent ? 0.55 : 1.0)
  Behavior on sunRise {
    NumberAnimation {
      duration: Style.duration(260)
      easing.type: Easing.Bezier
      easing.bezierCurve: Style.easeOut
    }
  }

  // Overall bar amplitude: collapsed when paused/stopped, full when active
  property real barsScale: isDown ? 0.22 : 1.0
  Behavior on barsScale {
    NumberAnimation {
      duration: Style.duration(220)
      easing.type: Easing.OutCubic
    }
  }

  // Dimmed opacity while paused or stopped
  property real markAlpha: zoraState === "stopped" ? 0.35 : (zoraState === "paused" ? 0.5 : 1.0)
  Behavior on markAlpha {
    NumberAnimation {
      duration: Style.duration(180)
      easing.type: Easing.OutCubic
    }
  }

  // Continuous wave phase, active only while capturing or running a job (and motion is enabled)
  property real wavePhase: 0.0
  NumberAnimation on wavePhase {
    running: canvas.isAnimating && canvas.visible && !canvas.reducedMotion
    from: 0.0
    to: Math.PI * 2.0
    duration: canvas.zoraState === "listening" ? 900 : 1300
    loops: Animation.Infinite
  }

  onSunRiseChanged: requestPaint()
  onBarsScaleChanged: requestPaint()
  onMarkAlphaChanged: requestPaint()
  onWavePhaseChanged: requestPaint()
  onZoraStateChanged: requestPaint()
  onStrokeColorChanged: requestPaint()
  onAccentColorChanged: requestPaint()
  onUrgentColorChanged: requestPaint()

  onPaint: {
    var ctx = getContext("2d")
    ctx.reset()

    var w = width
    var h = height
    var cx = w * 0.5
    var horizonY = h * 0.52
    var sunRadius = w * 0.285
    var strokeW = Math.max(1.5, w * 0.088)

    var drawColor = isUrgent ? urgentColor : (isHighlighted ? accentColor : strokeColor)

    ctx.globalAlpha = markAlpha
    ctx.strokeStyle = drawColor
    ctx.fillStyle = drawColor
    ctx.lineWidth = strokeW
    ctx.lineCap = "round"

    // 1. Rising sun arc clipped cleanly above the horizon line.
    // When sunRise == 0, the arc center drops by sunRadius + strokeW so the sun
    // is fully tucked below the horizon; at sunRise == 1, it rests right on it.
    var sunCenterY = horizonY + (1.0 - sunRise) * (sunRadius + strokeW * 1.1)
    if (sunRise > 0.01) {
      ctx.save()
      ctx.beginPath()
      ctx.rect(0, 0, w, horizonY)
      ctx.clip()

      ctx.beginPath()
      ctx.arc(cx, sunCenterY, sunRadius, Math.PI, 0, false)
      ctx.stroke()
      ctx.restore()
    }

    // 2. Horizon line
    var hMargin = w * 0.09
    ctx.beginPath()
    ctx.moveTo(hMargin, horizonY)
    ctx.lineTo(w - hMargin, horizonY)
    ctx.stroke()

    // 3. Five vertical soundwave reflection bars below the horizon
    var baseHeights = [0.34, 0.70, 1.0, 0.70, 0.34]
    var maxBarH = h * 0.29
    var barTop = horizonY + strokeW * 1.55
    var barSpacing = w * 0.16
    var barWidth = Math.max(1.4, w * 0.078)

    ctx.lineWidth = barWidth
    for (var i = 0; i < 5; i++) {
      var bx = cx + (i - 2) * barSpacing
      var factor = baseHeights[i] * barsScale

      if (zoraState === "listening") {
        // Energetic live voice ripple
        var ripple = 0.55 + 0.45 * Math.abs(Math.sin(wavePhase + i * 1.15))
        factor = Math.max(0.28, baseHeights[i] * ripple * 1.1)
      } else if (zoraState === "running") {
        // Calm left-to-right sweep while the agent works
        var sweep = 0.55 + 0.45 * Math.sin(wavePhase - i * 0.85)
        factor = Math.max(0.25, baseHeights[i] * sweep)
      }

      var bh = Math.max(1.0, maxBarH * Math.min(1.0, factor))
      ctx.beginPath()
      ctx.moveTo(bx, barTop)
      ctx.lineTo(bx, barTop + bh)
      ctx.stroke()
    }
  }
}
