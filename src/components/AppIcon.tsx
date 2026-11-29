import { useId } from "react";

export function AppIcon({ size, animated = false }: { size: number; animated?: boolean }) {
  const uid = useId().replace(/:/g, "");
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox="0 0 512 512"
      width={size}
      height={size}
      fill="none"
      aria-hidden="true"
      className={animated ? "app-icon-animated" : undefined}
      style={{ flexShrink: 0, display: "block" }}
    >
      <defs>
        <linearGradient id={`${uid}-chassis`} x1="80" y1="24" x2="432" y2="488" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#1C1E26" />
          <stop offset="48%" stopColor="#101116" />
          <stop offset="100%" stopColor="#090A0E" />
        </linearGradient>
        <radialGradient
          id={`${uid}-glow`}
          cx="0"
          cy="0"
          r="1"
          gradientUnits="userSpaceOnUse"
          gradientTransform="translate(352 376) rotate(-132) scale(320 290)"
        >
          <stop offset="0%" stopColor="#475BFF" stopOpacity="0.34" />
          <stop offset="60%" stopColor="#475BFF" stopOpacity="0.07" />
          <stop offset="100%" stopColor="#475BFF" stopOpacity="0" />
        </radialGradient>
        <linearGradient id={`${uid}-rim`} x1="40" y1="32" x2="472" y2="480" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#FFFDFA" stopOpacity="0.28" />
          <stop offset="45%" stopColor="#FFFDFA" stopOpacity="0.06" />
          <stop offset="100%" stopColor="#7D8EFF" stopOpacity="0.24" />
        </linearGradient>
        <linearGradient id={`${uid}-paper`} x1="236" y1="112" x2="132" y2="396" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#FFFDFA" />
          <stop offset="64%" stopColor="#F3F1ED" />
          <stop offset="100%" stopColor="#DCE0EF" />
        </linearGradient>
        <linearGradient id={`${uid}-shadow`} x1="239" y1="162" x2="195" y2="181" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#0B0E1D" stopOpacity="0.40" />
          <stop offset="48%" stopColor="#0B0E1D" stopOpacity="0.12" />
          <stop offset="100%" stopColor="#0B0E1D" stopOpacity="0" />
        </linearGradient>
        <linearGradient id={`${uid}-cobalt`} x1="226" y1="108" x2="388" y2="398" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#8F9DFF" />
          <stop offset="28%" stopColor="#5A6CFF" />
          <stop offset="68%" stopColor="#475BFF" />
          <stop offset="100%" stopColor="#2537D6" />
        </linearGradient>
        <linearGradient id={`${uid}-bridge`} x1="168" y1="304" x2="344" y2="304" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#19258C" />
          <stop offset="50%" stopColor="#3D51EA" />
          <stop offset="100%" stopColor="#172385" />
        </linearGradient>
        <clipPath id={`${uid}-clip`}>
          <path d="M214.4 119.2C216.9 113 222.9 109 229.6 109H248L258 207L185.7 387.8C183.3 393.9 177.4 398 170.8 398H117.2C107.6 398 101.2 388.2 104.9 379.3L214.4 119.2Z" />
        </clipPath>
      </defs>

      <rect x="24" y="24" width="464" height="464" rx="110" fill={`url(#${uid}-chassis)`} />
      <rect x="24" y="24" width="464" height="464" rx="110" fill={`url(#${uid}-glow)`} />
      <rect x="26" y="26" width="460" height="460" rx="108" stroke={`url(#${uid}-rim)`} strokeWidth="4" />
      <rect x="64" y="64" width="384" height="384" rx="76" stroke="#FFFDFA" strokeOpacity="0.045" strokeWidth="2" />

      <path d="M156 276H348L368 332H136L156 276Z" fill={`url(#${uid}-bridge)`} />
      <path d="M172 277.5H332" stroke="#9BA8FF" strokeOpacity="0.42" strokeWidth="2" />

      <g clipPath={`url(#${uid}-clip)`}>
        <rect x="96" y="104" width="172" height="300" fill={`url(#${uid}-paper)`} />
        <rect x="96" y="104" width="172" height="300" fill={`url(#${uid}-shadow)`} />
      </g>

      <path
        d="M222.5 109H283.2C291.6 109 299.2 114.1 302.3 121.9L407.1 379.3C410.8 388.2 404.4 398 394.8 398H341.2C334.6 398 328.7 393.9 326.3 387.8L218.2 117.5C216.5 113.3 218.8 109 222.5 109Z"
        fill={`url(#${uid}-cobalt)`}
      />
      <path
        d="M220.2 115L327.6 383.5"
        stroke="#C6CEFF"
        strokeOpacity="0.52"
        strokeWidth="2.2"
        strokeLinecap="round"
      />
    </svg>
  );
}
