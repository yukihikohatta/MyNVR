import { cn } from "@/lib/utils";

type LogoProps = {
  className?: string;
};

// the MyNVR logo: a camera lens with a recording light
export default function Logo({ className }: LogoProps) {
  return (
    <svg viewBox="0 0 512 512" className={cn("fill-current", className)}>
      <path
        fillRule="evenodd"
        d="M56 256a200 200 0 1 0 400 0a200 200 0 1 0 -400 0zM106 256a150 150 0 1 0 300 0a150 150 0 1 0 -300 0zM176 256a80 80 0 1 0 160 0a80 80 0 1 0 -160 0zM394 82a36 36 0 1 0 72 0a36 36 0 1 0 -72 0z"
      />
    </svg>
  );
}
