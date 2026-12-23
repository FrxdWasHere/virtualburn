import * as React from "react";

import { cn } from "@/lib/utils";

export interface ProgressProps extends React.HTMLAttributes<HTMLDivElement> {
  /** 0–100. Values outside the range are clamped for display. */
  value: number;
  /** Accessible label, e.g. "Disc capacity used" or "ISO creation progress". */
  label: string;
  tone?: "accent" | "danger" | "success";
}

/**
 * Progress bar as a plain div with role="progressbar" — no Radix dependency.
 * The fill width is driven entirely by the real value passed in.
 */
const Progress = React.forwardRef<HTMLDivElement, ProgressProps>(
  ({ className, value, label, tone = "accent", ...props }, ref) => {
    const clamped = Math.min(100, Math.max(0, Number.isFinite(value) ? value : 0));
    return (
      <div
        ref={ref}
        role="progressbar"
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(clamped)}
        className={cn(
          "relative h-2.5 w-full overflow-hidden rounded-full border border-border bg-surface-inset",
          className,
        )}
        {...props}
      >
        <div
          className={cn(
            "h-full rounded-full transition-[width] duration-200 ease-out",
            tone === "accent" && "bg-accent",
            tone === "danger" && "bg-danger",
            tone === "success" && "bg-success",
          )}
          style={{ width: `${clamped}%` }}
        />
      </div>
    );
  },
);
Progress.displayName = "Progress";

export { Progress };
