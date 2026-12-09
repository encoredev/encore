import type { ReactNode } from "react";

import "./globals.css";

export const metadata = {
  title: "multi-service-example · Next.js",
  description: "A service-hosted Encore frontend",
};

export default function RootLayout({ children }: { children: ReactNode }) {
  return (
    <html lang="en">
      <body>{children}</body>
    </html>
  );
}
